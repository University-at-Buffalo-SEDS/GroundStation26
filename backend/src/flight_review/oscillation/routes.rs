//! The oscillation review's routes and its saved settings
//! (docs/loadcell-oscillation.md section 4):
//!
//! - `GET  /api/flight_review/recording/{id}/oscillation`: the review with
//!   the recording's saved settings, else the defaults (view permission).
//! - `POST /api/flight_review/recording/{id}/oscillation/preview`: the review
//!   with the settings in the body; nothing is saved (view permission).
//! - `PUT  /api/flight_review/recording/{id}/oscillation/settings`: saves the
//!   settings for that recording (an administrator: Settings access
//!   `loadcell_oscillation`) and answers the review with them.
//! - `GET  /api/flight_review/recording/{id}/oscillation/export.csv`: the
//!   review with the saved settings (else the defaults) as CSV.
//!
//! The settings live in `<data>/loadcell_oscillation/`, one file per
//! recording, apart from the recording: a recording is never written.
use super::*;
use crate::auth::{AuthPrincipal, Permission};
use crate::flight_review::{data, flight, labels, motor};
use crate::recording_replay::sources::{self, Source as Replay};
use crate::state::AppState;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path as AxPath, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) const DIR: &str = "loadcell_oscillation";

#[derive(Serialize, Deserialize)]
struct Stored {
    format: String,
    version: u32,
    source_id: String,
    settings: Settings,
    saved_by: String,
    saved_ms: i64,
}

/// The settings file of one recording: its id made file-safe, plus a short
/// hash of the exact id so two ids never share a file.
pub(crate) fn settings_path(root: &Path, id: &str) -> PathBuf {
    let safe: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(120)
        .collect();
    let digest = ring::digest::digest(&ring::digest::SHA256, id.as_bytes());
    let hash: String = digest.as_ref()[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    root.join(DIR).join(format!("{safe}-{hash}.json"))
}

/// The saved settings of a recording, when there are valid ones.
pub(crate) fn read_saved(root: &Path, id: &str) -> Option<(Settings, Saved)> {
    let stored: Stored =
        serde_json::from_slice(&std::fs::read(settings_path(root, id)).ok()?).ok()?;
    (stored.source_id == id && stored.settings.validate().is_ok()).then(|| {
        (
            stored.settings,
            Saved {
                saved_by: stored.saved_by,
                saved_ms: stored.saved_ms,
            },
        )
    })
}

pub(crate) fn write_saved(
    root: &Path,
    id: &str,
    settings: &Settings,
    actor: &str,
    now_ms: i64,
) -> std::io::Result<Saved> {
    let stored = Stored {
        format: format!("{FORMAT}-settings"),
        version: 1,
        source_id: id.to_owned(),
        settings: settings.clone(),
        saved_by: actor.to_owned(),
        saved_ms: now_ms,
    };
    crate::recording_store::write_atomic(
        &settings_path(root, id),
        &serde_json::to_vec_pretty(&stored).unwrap_or_default(),
    )?;
    Ok(Saved {
        saved_by: stored.saved_by,
        saved_ms: now_ms,
    })
}

fn error(status: StatusCode, text: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({"error": text.into()}))).into_response()
}

/// Saving needs an administrator, as the Settings access entry says.
fn may_save(principal: &AuthPrincipal) -> bool {
    !principal.anonymous && principal.is_admin()
}

/// A recording's load-cell inputs (telemetry, the HTFP live stream and the
/// attached DAQ launch file, merged as the burn report merges them) and how
/// the review names it.
pub(crate) async fn load_inputs(
    state: &Arc<AppState>,
    id: &str,
) -> Result<(Inputs, Context), Response> {
    let not_found = || {
        error(
            StatusCode::NOT_FOUND,
            "Recording not found. Refresh the recording list.",
        )
    };
    let source = Replay::parse(id).ok_or_else(not_found)?;
    let pool = sources::open(state, id).await.map_err(|status| {
        error(
            status,
            match status {
                StatusCode::NOT_FOUND => "Recording not found. Refresh the recording list.",
                StatusCode::PAYLOAD_TOO_LARGE => {
                    "The recording is too large to review at once; choose a shorter range."
                }
                _ => "The recording cannot be read.",
            },
        )
    })?;
    let root = crate::recording_export::directory(state);
    let read = data::read_pool(&pool, None, None).await;
    if matches!(source, Replay::File(_)) {
        pool.close().await;
    }
    let data = read.map_err(|e| {
        log::info!("oscillation review of {id}: {e:#}");
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "The recording cannot be reviewed.",
        )
    })?;
    let context = crate::flight_review::source_context(&root, &source).await;
    let (_, _, provenance) = flight::context(&data);
    let provenance = provenance.or(context.provenance.clone());
    let mut label = context.label.clone().unwrap_or_else(|| id.to_owned());
    let mut simulated = context.simulated || labels::provenance_simulated(provenance.as_deref());
    if let Replay::Fire(fire) = &source
        && let Some(record) = crate::fire_archive::get(&root, fire)
    {
        label = record.label.clone();
        simulated |= record.simulated;
    }
    let inputs = motor::inputs(&data, context.extra_daq);
    Ok((
        inputs,
        Context {
            source_id: id.to_owned(),
            label,
            simulated,
            ..Context::default()
        },
    ))
}

async fn run(inputs: Inputs, settings: Settings, ctx: Context) -> Response {
    match tokio::task::spawn_blocking(move || analyze(&inputs, &settings, ctx)).await {
        Ok(Ok(analysis)) => ([(header::CACHE_CONTROL, "no-store")], Json(analysis)).into_response(),
        Ok(Err(reason)) => error(StatusCode::UNPROCESSABLE_ENTITY, reason),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "The review failed."),
    }
}

/// The saved settings (origin `saved`) or the defaults (`default`).
fn saved_or_default(root: &Path, id: &str, ctx: &mut Context) -> Settings {
    match read_saved(root, id) {
        Some((settings, saved)) => {
            ctx.settings_origin = "saved".into();
            ctx.saved = Some(saved);
            settings
        }
        None => {
            ctx.settings_origin = "default".into();
            Settings::default()
        }
    }
}

async fn get_analysis(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(response) => return response,
        };
    let (inputs, mut ctx) = match load_inputs(&state, &id).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    ctx.can_save = may_save(&principal);
    let root = crate::recording_export::directory(&state);
    let settings = saved_or_default(&root, &id, &mut ctx);
    run(inputs, settings, ctx).await
}

fn parse_settings(body: &Bytes) -> Result<Settings, Response> {
    let settings: Settings = serde_json::from_slice(body)
        .map_err(|e| error(StatusCode::BAD_REQUEST, format!("Bad settings: {e}")))?;
    settings
        .validate()
        .map_err(|e| error(StatusCode::BAD_REQUEST, e))?;
    Ok(settings)
}

async fn post_preview(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
    body: Bytes,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(response) => return response,
        };
    let settings = match parse_settings(&body) {
        Ok(s) => s,
        Err(response) => return response,
    };
    let (inputs, mut ctx) = match load_inputs(&state, &id).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    ctx.can_save = may_save(&principal);
    ctx.settings_origin = "request".into();
    let root = crate::recording_export::directory(&state);
    ctx.saved = read_saved(&root, &id).map(|(_, saved)| saved);
    run(inputs, settings, ctx).await
}

async fn put_settings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
    body: Bytes,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(response) => return response,
        };
    if !may_save(&principal) {
        return error(
            StatusCode::FORBIDDEN,
            "Saving the oscillation filter needs settings permission (an administrator).",
        );
    }
    let settings = match parse_settings(&body) {
        Ok(s) => s,
        Err(response) => return response,
    };
    let (inputs, mut ctx) = match load_inputs(&state, &id).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    // Only settings this recording can be reviewed with are saved.
    let check = {
        let (inputs, settings, ctx) = (inputs.clone(), settings.clone(), ctx.clone());
        tokio::task::spawn_blocking(move || analyze(&inputs, &settings, ctx).map(|_| ())).await
    };
    match check {
        Ok(Ok(())) => {}
        Ok(Err(reason)) => return error(StatusCode::UNPROCESSABLE_ENTITY, reason),
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "The review failed."),
    }
    let actor = principal.username.clone().unwrap_or_default();
    let root = crate::recording_export::directory(&state);
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let saved = {
        let (root, id, settings, actor) =
            (root.clone(), id.clone(), settings.clone(), actor.clone());
        tokio::task::spawn_blocking(move || write_saved(&root, &id, &settings, &actor, now)).await
    };
    match saved {
        Ok(Ok(saved)) => {
            let filter = filter_label(&settings);
            crate::web::persist_message_db_only(
                &state,
                format!(
                    "Load-cell oscillation review of {} saved by {actor}: {} window, {}.",
                    ctx.label,
                    settings.window,
                    if filter.is_empty() {
                        "no filter".to_owned()
                    } else {
                        filter
                    }
                ),
            );
            ctx.saved = Some(saved);
        }
        Ok(Err(e)) => {
            log::warn!("oscillation settings for {id}: {e}");
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Not saved: the station could not write the settings.",
            );
        }
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "Not saved."),
    }
    ctx.can_save = true;
    ctx.settings_origin = "saved".into();
    run(inputs, settings, ctx).await
}

async fn get_csv(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    let (inputs, mut ctx) = match load_inputs(&state, &id).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    let root = crate::recording_export::directory(&state);
    let settings = saved_or_default(&root, &id, &mut ctx);
    match tokio::task::spawn_blocking(move || analyze(&inputs, &settings, ctx)).await {
        Ok(Ok(analysis)) => {
            let stem = crate::flight_review::export::file_stem(&analysis.label);
            (
                [
                    (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_owned()),
                    (
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"loadcell-oscillation-{stem}.csv\""),
                    ),
                    (header::CACHE_CONTROL, "no-store".to_owned()),
                ],
                csv(&analysis),
            )
                .into_response()
        }
        Ok(Err(reason)) => error(StatusCode::UNPROCESSABLE_ENTITY, reason),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "The review failed."),
    }
}

/// The review with the recording's saved settings for its motor export, or
/// None when nothing is saved (or the loaded range holds no burn).
pub(crate) async fn saved_for_export(
    root: &Path,
    id: &str,
    loaded: &crate::flight_review::Loaded,
) -> Option<Analysis> {
    let (settings, saved) = read_saved(root, id)?;
    let inputs = motor::inputs(&loaded.data, loaded.extra_daq.clone());
    let ctx = Context {
        source_id: id.to_owned(),
        label: loaded.review.label.clone(),
        simulated: loaded.review.motor_simulated,
        settings_origin: "saved".into(),
        saved: Some(saved),
        can_save: false,
    };
    match tokio::task::spawn_blocking(move || analyze(&inputs, &settings, ctx)).await {
        Ok(Ok(analysis)) => Some(analysis),
        Ok(Err(reason)) => {
            log::info!("motor export of {id}: no oscillation review ({reason})");
            None
        }
        Err(_) => None,
    }
}

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/flight_review/recording/{id}/oscillation",
            get(get_analysis),
        )
        .route(
            "/api/flight_review/recording/{id}/oscillation/preview",
            post(post_preview),
        )
        .route(
            "/api/flight_review/recording/{id}/oscillation/settings",
            put(put_settings),
        )
        .route(
            "/api/flight_review/recording/{id}/oscillation/export.csv",
            get(get_csv),
        )
}
