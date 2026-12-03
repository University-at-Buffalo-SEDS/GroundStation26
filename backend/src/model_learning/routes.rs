//! HTTP routes of the model learning (docs/model-learning.md, "API").
use super::*;
use crate::auth::{AuthPrincipal, Permission};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path as AxPath, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use std::sync::Arc;

const MAX_IMPORT_BYTES: usize = 16 * 1024 * 1024;

fn error(status: StatusCode, text: impl Into<String>) -> Response {
    (status, Json(json!({"error": text.into()}))).into_response()
}

fn now_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}

/// Review and candidate actions need permission to send commands, as the
/// fire archive's review does.
async fn operator(state: &Arc<AppState>, headers: &HeaderMap) -> Result<AuthPrincipal, Response> {
    let p = crate::web::authorize_headers(state, headers, Permission::ViewData).await?;
    if p.anonymous || !p.permissions.send_commands {
        return Err(error(
            StatusCode::FORBIDDEN,
            "Reviewing the model learning needs permission to send commands.",
        ));
    }
    Ok(p)
}

/// The learning's state for a client: the active version, the candidate (in
/// full: its quality, changes and rejections are what a reviewer reads), every
/// version's summary and the flights.
pub(crate) fn view(state: &AppState) -> Value {
    let data = data_dir(state);
    let store = load_store(&data);
    let flights = load_flights(&data);
    let fires = crate::fire_archive::fit_inputs(state);
    json!({
        "active": store.active(),
        "candidate": store.candidate(),
        "versions": store.versions.iter().rev().map(version_summary).collect::<Vec<_>>(),
        "flights": flights.iter().rev().map(flight_summary).collect::<Vec<_>>(),
        "data": {
            "fires_accepted": fires.len(),
            "flights_accepted": flights.iter().filter(|f| f.usable()).count(),
            "flights_pending": flights.iter().filter(|f| f.review.status == "pending").count(),
        },
        "large_change_pct": LARGE_CHANGE * 100.0,
    })
}

async fn get_view(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return r;
    }
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(view(&state)),
    )
        .into_response()
}

async fn get_version(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(version): AxPath<u32>,
) -> Response {
    if let Err(r) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return r;
    }
    match load_store(&data_dir(&state))
        .versions
        .into_iter()
        .find(|v| v.version == version)
    {
        Some(v) => Json(v).into_response(),
        None => error(
            StatusCode::NOT_FOUND,
            format!("No model version {version}."),
        ),
    }
}

async fn post_candidate(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let p = match operator(&state, &headers).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let by = p.username.clone();
    let st = state.clone();
    match tokio::task::spawn_blocking(move || build_candidate(&st, by)).await {
        Ok(Ok(v)) => {
            crate::web::persist_message_db_only(
                &state,
                format!(
                    "Model learning: candidate version {} computed by {} from {} fire(s) and {} flight(s); it is not used until it is accepted.",
                    v.version,
                    p.username.unwrap_or_default(),
                    v.provenance.fires.len(),
                    v.provenance.flights.len()
                ),
            );
            Json(v).into_response()
        }
        Ok(Err((s, t))) => error(s, t),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "The learning failed."),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ReviewBody {
    notes: String,
    confirm_large_change: bool,
}

async fn post_accept(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(version): AxPath<u32>,
    body: Bytes,
) -> Response {
    let p = match operator(&state, &headers).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let b: ReviewBody = if body.is_empty() {
        ReviewBody::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(b) => b,
            Err(e) => return error(StatusCode::BAD_REQUEST, format!("Invalid body: {e}")),
        }
    };
    match accept(
        &data_dir(&state),
        version,
        p.username.clone(),
        &b.notes,
        b.confirm_large_change,
        now_ms(),
    ) {
        Ok(v) => {
            crate::web::persist_message_db_only(
                &state,
                format!(
                    "Model learning: version {} accepted by {}; plans now fly it ({}).",
                    v.version,
                    p.username.unwrap_or_default(),
                    v.params.components().join(", ")
                ),
            );
            Json(v).into_response()
        }
        Err((s, t)) => error(s, t),
    }
}

async fn post_reject(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(version): AxPath<u32>,
    body: Bytes,
) -> Response {
    let p = match operator(&state, &headers).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let b: ReviewBody = serde_json::from_slice(&body).unwrap_or_default();
    match reject(
        &data_dir(&state),
        version,
        p.username.clone(),
        &b.notes,
        now_ms(),
    ) {
        Ok(v) => Json(v).into_response(),
        Err((s, t)) => error(s, t),
    }
}

async fn post_deactivate(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let p = match operator(&state, &headers).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    match deactivate(&data_dir(&state)) {
        Ok(was) => {
            if let Some(v) = was {
                crate::web::persist_message_db_only(
                    &state,
                    format!(
                        "Model learning: version {v} set aside by {}; plans fly the base models.",
                        p.username.unwrap_or_default()
                    ),
                );
            }
            Json(view(&state)).into_response()
        }
        Err((s, t)) => error(s, t),
    }
}

async fn get_flight(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
) -> Response {
    if let Err(r) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return r;
    }
    match load_flight(&data_dir(&state), &id) {
        Some(f) => Json(f).into_response(),
        None => error(StatusCode::NOT_FOUND, "No such flight."),
    }
}

/// An administrator imports a flight (another station's record, a flight
/// reconstructed from the FC's SD card). It starts pending.
async fn post_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let p = match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if p.anonymous || !p.is_admin() {
        return error(
            StatusCode::FORBIDDEN,
            "Importing a flight needs an administrator.",
        );
    }
    let mut rec: FlightRecord = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return error(
                StatusCode::BAD_REQUEST,
                format!("Invalid flight record: {e}"),
            );
        }
    };
    if !safe_id(&rec.id) {
        return error(
            StatusCode::BAD_REQUEST,
            "The id must be 1-96 letters, digits, '-' or '_'.",
        );
    }
    if rec.samples.iter().any(|s| !s.t_s.is_finite()) || rec.samples.len() > 200_000 {
        return error(
            StatusCode::BAD_REQUEST,
            "Samples need finite times (at most 200 000).",
        );
    }
    let data = data_dir(&state);
    if load_flight(&data, &rec.id).is_some() {
        return error(StatusCode::CONFLICT, format!("Flight {} exists.", rec.id));
    }
    if rec.source.is_empty() {
        rec.source = "import".into();
    }
    if rec.created_ms == 0 {
        rec.created_ms = now_ms();
    }
    rec.review = crate::fire_archive::Review {
        status: "pending".into(),
        ..Default::default()
    };
    if let Err(e) = save_flight(&data, &rec) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("Not saved: {e}"));
    }
    Json(flight_summary(&rec)).into_response()
}

#[derive(Deserialize)]
struct FlightReview {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    exclude_from_fit: Option<bool>,
    #[serde(default)]
    notes: Option<String>,
}

/// Review a flight: accepted flights enter the next candidate.
async fn patch_flight(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
    body: Bytes,
) -> Response {
    let p = match operator(&state, &headers).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let b: FlightReview = match serde_json::from_slice(&body) {
        Ok(b) => b,
        Err(e) => return error(StatusCode::BAD_REQUEST, format!("Invalid review: {e}")),
    };
    let data = data_dir(&state);
    let Some(mut rec) = load_flight(&data, &id) else {
        return error(StatusCode::NOT_FOUND, "No such flight.");
    };
    if let Some(s) = b.status {
        if !matches!(s.as_str(), "pending" | "accepted" | "rejected") {
            return error(
                StatusCode::BAD_REQUEST,
                "status must be pending, accepted or rejected.",
            );
        }
        rec.review.status = s;
    }
    if let Some(x) = b.exclude_from_fit {
        rec.review.exclude_from_fit = x;
    }
    if let Some(n) = b.notes {
        rec.review.notes = n;
    }
    rec.review.reviewed_by = p.username.clone();
    rec.review.reviewed_ms = Some(now_ms());
    if let Err(e) = save_flight(&data, &rec) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("Not saved: {e}"));
    }
    crate::web::persist_message_db_only(
        &state,
        format!(
            "Model learning: flight {} reviewed by {}: {}{}.",
            rec.id,
            p.username.unwrap_or_default(),
            rec.review.status,
            if rec.review.exclude_from_fit {
                ", excluded"
            } else {
                ""
            }
        ),
    );
    Json(flight_summary(&rec)).into_response()
}

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/model_learning", get(get_view))
        .route("/api/model_learning/candidate", post(post_candidate))
        .route("/api/model_learning/deactivate", post(post_deactivate))
        .route("/api/model_learning/versions/{version}", get(get_version))
        .route(
            "/api/model_learning/versions/{version}/accept",
            post(post_accept),
        )
        .route(
            "/api/model_learning/versions/{version}/reject",
            post(post_reject),
        )
        .route(
            "/api/model_learning/flights",
            post(post_import).layer(axum::extract::DefaultBodyLimit::max(MAX_IMPORT_BYTES)),
        )
        .route(
            "/api/model_learning/flights/{id}",
            get(get_flight).patch(patch_flight),
        )
}
