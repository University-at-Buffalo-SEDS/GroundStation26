//! A persistent, read-only credential for the clean Programme. The auth database holds only its digest.
use super::*;
use axum::{Json, extract::State};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{digest, rand::SecureRandom};
use serde::Deserialize;
use serde_json::json;

pub(super) const PREFIX: &str = "obs1.";

pub(super) fn routes() -> Router<Arc<MediaState>> {
    Router::new()
        .route("/api/studio/obs-key", get(status).post(issue))
        .route("/api/studio/obs-key/{key_id}", delete(revoke))
        .layer(DefaultBodyLimit::max(1024))
}

pub(super) fn refusal(status: StatusCode, code: &str, reason: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"code":code,"reason":reason,"error":reason})),
    )
        .into_response()
}

fn database_error(_: sqlx::Error) -> Response {
    refusal(
        StatusCode::INTERNAL_SERVER_ERROR,
        "obs_key_store_unavailable",
        "The station could not read or save the OBS source key.",
    )
}

fn changed() -> Response {
    refusal(
        StatusCode::CONFLICT,
        "obs_key_changed",
        "The OBS source key changed. Refresh its status.",
    )
}

pub(super) fn invalid() -> Response {
    refusal(
        StatusCode::UNAUTHORIZED,
        "obs_key_invalid",
        "The OBS source key is invalid or was revoked.",
    )
}

fn reply(status: StatusCode, value: serde_json::Value) -> Response {
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Json(value),
    )
        .into_response()
}

async fn manager(state: &MediaState, headers: &HeaderMap) -> ApiResult<()> {
    let principal = crate::web::authorize_headers(&state.app, headers, Permission::ViewData)
        .await
        .map_err(|response| {
            refusal(
                response.status(),
                "stream_manager_required",
                "Sign in as a stream manager to manage the OBS source key.",
            )
        })?;
    if principal.can_manage_stream() {
        return Ok(());
    }
    Err(refusal(
        StatusCode::FORBIDDEN,
        "stream_manager_required",
        "A stream manager must manage the OBS source key.",
    ))
}

async fn status(State(state): State<Arc<MediaState>>, headers: HeaderMap) -> ApiResult<Response> {
    manager(&state, &headers).await?;
    let id: Option<String> = sqlx::query_scalar("SELECT key_id FROM media_obs_key WHERE slot=1")
        .fetch_optional(&state.app.auth_db)
        .await
        .map_err(database_error)?;
    Ok(reply(StatusCode::OK, json!({"key_id":id})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Issue {
    replace_key_id: Option<String>,
}

async fn issue(
    State(state): State<Arc<MediaState>>,
    headers: HeaderMap,
    request: Result<Json<Issue>, axum::extract::rejection::JsonRejection>,
) -> ApiResult<Response> {
    manager(&state, &headers).await?;
    let Json(request) = request.map_err(|error| {
        refusal(
            error.status(),
            "obs_key_request_invalid",
            "Send the current key ID to replace an OBS source key.",
        )
    })?;
    // The key ID is its own random value: a status reply reveals nothing
    // about the secret or its stored digest.
    let mut secret = [0_u8; 32];
    let mut id = [0_u8; 16];
    let random = ring::rand::SystemRandom::new();
    random
        .fill(&mut secret)
        .and_then(|()| random.fill(&mut id))
        .map_err(|_| {
            refusal(
                StatusCode::INTERNAL_SERVER_ERROR,
                "obs_key_generation_failed",
                "The station could not create an OBS source key.",
            )
        })?;
    let digest = digest::digest(&digest::SHA256, &secret);
    let key_id = URL_SAFE_NO_PAD.encode(id);
    let row = if let Some(previous) = request.replace_key_id {
        sqlx::query("UPDATE media_obs_key SET key_id=?, digest=? WHERE slot=1 AND key_id=?")
            .bind(&key_id).bind(digest.as_ref()).bind(previous).execute(&state.app.auth_db).await
    } else {
        sqlx::query("INSERT INTO media_obs_key(slot,key_id,digest) VALUES(1,?,?) ON CONFLICT(slot) DO NOTHING")
            .bind(&key_id).bind(digest.as_ref()).execute(&state.app.auth_db).await
    }.map_err(database_error)?;
    if row.rows_affected() != 1 {
        return Err(changed());
    }
    let token = URL_SAFE_NO_PAD.encode(secret);
    Ok(reply(
        StatusCode::CREATED,
        json!({"key_id":key_id, "program_url":format!("/api/media-assets/program?clean=1&ticket={PREFIX}{token}")}),
    ))
}

async fn revoke(
    State(state): State<Arc<MediaState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    manager(&state, &headers).await?;
    let deleted = sqlx::query("DELETE FROM media_obs_key WHERE slot=1 AND key_id=?")
        .bind(id)
        .execute(&state.app.auth_db)
        .await
        .map_err(database_error)?;
    if deleted.rows_affected() != 1 {
        return Err(changed());
    }
    Ok(reply(StatusCode::OK, json!({"key_id":null})))
}

pub(super) async fn verify(state: &MediaState, token: &str) -> ApiResult<String> {
    let encoded = token
        .strip_prefix(PREFIX)
        .filter(|s| s.len() == 43)
        .ok_or_else(invalid)?;
    let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?;
    let hash = digest::digest(&digest::SHA256, &bytes);
    sqlx::query_scalar("SELECT key_id FROM media_obs_key WHERE slot=1 AND digest=?")
        .bind(hash.as_ref())
        .fetch_optional(&state.app.auth_db)
        .await
        .map_err(database_error)?
        .ok_or_else(invalid)
}

pub(super) async fn check_parent(state: &MediaState, id: &str) -> ApiResult<()> {
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM media_obs_key WHERE slot=1 AND key_id=?)")
            .bind(id)
            .fetch_one(&state.app.auth_db)
            .await
            .map_err(database_error)?;
    if exists { Ok(()) } else { Err(invalid()) }
}
