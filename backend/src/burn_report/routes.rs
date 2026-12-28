//! The burn report HTTP routes.
use super::*;

async fn get_list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    let root = crate::recording_export::directory(&state);
    let (reports, missing) =
        tokio::task::spawn_blocking(move || (list(&root), store::list_missing(&root)))
            .await
            .unwrap_or_default();
    let summaries: Vec<_> = reports.iter().map(BurnReport::summary).collect();
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(json!({ "reports": summaries, "missing": missing })),
    )
        .into_response()
}

async fn get_one(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    let root = crate::recording_export::directory(&state);
    match tokio::task::spawn_blocking(move || find(&root, &id))
        .await
        .ok()
        .flatten()
    {
        Some(report) => (
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json(report.with_comparison()),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "No such burn report."})),
        )
            .into_response(),
    }
}

pub(crate) fn routes() -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .route("/api/burn_reports", axum::routing::get(get_list))
        .route("/api/burn_reports/{id}", axum::routing::get(get_one))
}
