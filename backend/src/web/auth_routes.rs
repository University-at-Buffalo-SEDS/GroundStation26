//! Config bundle routes, bearer-token authorization, login and sessions.

use super::*;

/// The configuration routes a replay bundle snapshots, with the same
/// handlers as `router` (`recording_bundle`).
pub(crate) fn bundle_config_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/boards", get(get_boards))
        .route("/api/layout", get(get_layout))
        .route("/api/calibration_config", get(get_calibration_config))
        .route("/api/map_config", get(get_map_config))
        .route("/api/calibration", get(get_loadcell_calibration))
        .route("/tiles/{z}/{x}/{y}", get(get_tile_jpg))
        .route("/api/antenna/status", get(get_antenna_status))
        .merge(crate::terrain::routes())
        // Station settings a replay's Settings page shows (recording_bundle_settings).
        .route("/api/auto_zero", get(get_auto_zero))
        .route("/api/flight_setup", get(get_flight_setup))
        .route("/api/fill_targets", get(get_fill_targets))
        .route("/api/calibration/kg50_input", get(get_kg50_input_status))
        .route(
            "/api/calibration/kg1000_input",
            get(get_kg1000_input_status),
        )
        .route("/api/i18n/catalog", get(get_translation_catalog))
}
/// Pulls a bearer token out of the Authorization header.
pub(crate) fn bearer_token_from_headers(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}
/// Converts auth-domain failures into the matching HTTP response.
pub(super) fn auth_failure_response(err: AuthFailure) -> axum::response::Response {
    match err {
        AuthFailure::Unauthorized(msg) => (StatusCode::UNAUTHORIZED, msg).into_response(),
        AuthFailure::Forbidden(msg) => (StatusCode::FORBIDDEN, msg).into_response(),
        AuthFailure::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}
/// Authorizes an HTTP request against the required permission set.
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
pub(crate) async fn authorize_headers(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    required: Permission,
) -> Result<crate::auth::AuthPrincipal, axum::response::Response> {
    state
        .auth
        .authorize_token(&state.auth_db, bearer_token_from_headers(headers), required)
        .await
        .map_err(auth_failure_response)
}
pub(crate) fn calibration_edit_forbidden_response() -> axum::response::Response {
    (
        StatusCode::FORBIDDEN,
        "Calibration edit permission required",
    )
        .into_response()
}
pub(crate) fn principal_can_edit_calibration(principal: &crate::auth::AuthPrincipal) -> bool {
    principal.calibration_access.edit
}
/// Creates a one-time login challenge bound to a username.
pub(crate) async fn login_challenge(
    State(state): State<Arc<AppState>>,
    Json(req): Json<LoginChallengeRequest>,
) -> impl IntoResponse {
    match state.auth.create_login_challenge(req).await {
        Ok(response) => Json(response).into_response(),
        Err(err) => auth_failure_response(err),
    }
}
/// Creates a new authenticated session from challenge-bound credentials.
pub(crate) async fn login(
    State(state): State<Arc<AppState>>,
    Json(req): Json<LoginRequest>,
) -> impl IntoResponse {
    match state.auth.login(&state.auth_db, req).await {
        Ok(response) => Json(response).into_response(),
        Err(err) => auth_failure_response(err),
    }
}
/// Returns whether the current request is associated with a valid session.
pub(super) async fn get_session_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    match state
        .auth
        .session_status(&state.auth_db, bearer_token_from_headers(&headers))
        .await
    {
        Ok(status) => Json(status).into_response(),
        Err(err) => auth_failure_response(err),
    }
}
/// Revokes the current session token when one is present.
pub(crate) async fn logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let Some(token) = bearer_token_from_headers(&headers) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    match state.auth.logout(&state.auth_db, token).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => auth_failure_response(err),
    }
}
