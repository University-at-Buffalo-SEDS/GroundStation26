//! The analysis' routes (docs/loadcell-oscillation.md section 7). Reads need
//! view permission; saving settings or runs needs an administrator
//! (settings access `loadcell_oscillation`).
//!
//! - `GET  …/{id}/oscillation`: the analysis with the recording's saved
//!   settings, else the defaults (the recommended filter).
//! - `POST …/{id}/oscillation/preview`: the analysis with the settings in
//!   the body; nothing is saved.
//! - `PUT  …/{id}/oscillation/settings`: saves the settings (admin).
//! - `GET  …/{id}/oscillation/export.csv` and `export.zip`: the analysis
//!   with the saved settings (else the defaults) as CSV, or the full export.
//! - `POST …/{id}/oscillation/fft`: a custom FFT run (`custom.rs`).
//! - `GET  …/{id}/oscillation/fft.csv?spec=<RunSpec JSON>`: its CSV.
//! - `PUT  …/{id}/oscillation/runs`: saves a run with the recording (admin);
//!   `DELETE …/{id}/oscillation/runs/{run}` removes one (admin).
//! - `POST /api/flight_review/fft_plan`: a run's plan for a sample rate and
//!   sample count, or why it is impossible (no recording read).
//!
//! `…` is `/api/flight_review/recording`. Recordings are never written.
use super::*;
use crate::auth::{AuthPrincipal, Permission};
use crate::flight_review::{data, flight, labels, motor};
use crate::recording_replay::sources::{self, Source as Replay};
use crate::state::AppState;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path as AxPath, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

#[cfg(test)]
pub(crate) use super::store::settings_path;
pub(crate) use super::store::{read_saved, write_saved};

fn error(status: StatusCode, text: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({"error": text.into()}))).into_response()
}

/// Saving needs an administrator, as the Settings access entry says.
fn may_save(principal: &AuthPrincipal) -> bool {
    !principal.anonymous && principal.is_admin()
}

/// A recording's load-cell inputs (telemetry, the HTFP live stream and the
/// attached DAQ launch file, merged as the burn report merges them), the
/// network-only inputs, and how the analysis names it.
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
    let network = motor::network_inputs(&data);
    let inputs = motor::inputs(&data, context.extra_daq);
    let runs = {
        let (root, id) = (root.clone(), id.to_owned());
        tokio::task::spawn_blocking(move || store::runs(&root, &id))
            .await
            .unwrap_or_default()
    };
    Ok((
        inputs,
        Context {
            source_id: id.to_owned(),
            label,
            simulated,
            runs,
            network: Some(Arc::new(network)),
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

async fn viewer(state: &Arc<AppState>, headers: &HeaderMap) -> Result<AuthPrincipal, Response> {
    crate::web::authorize_headers(state, headers, Permission::ViewData).await
}

async fn get_analysis(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
) -> Response {
    let principal = match viewer(&state, &headers).await {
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

fn parse_spec(text: &[u8]) -> Result<custom::RunSpec, Response> {
    let spec: custom::RunSpec = serde_json::from_slice(text)
        .map_err(|e| error(StatusCode::BAD_REQUEST, format!("Bad run settings: {e}")))?;
    spec.validate()
        .map_err(|e| error(StatusCode::BAD_REQUEST, e))?;
    Ok(spec)
}

async fn post_preview(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
    body: Bytes,
) -> Response {
    let principal = match viewer(&state, &headers).await {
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
    let principal = match viewer(&state, &headers).await {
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
            let filter = match settings.mode {
                FilterMode::Manual => Filter {
                    notches: settings.notches.clone(),
                    lowpass_hz: settings.lowpass_hz,
                }
                .label(),
                m => m.label().to_owned(),
            };
            crate::web::persist_message_db_only(
                &state,
                format!(
                    "Load-cell FFT analysis of {} saved by {actor}: {} window, filter {}.",
                    ctx.label, settings.window, filter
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

fn attachment(kind: &str, name: String, body: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, kind.to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
            (header::CACHE_CONTROL, "no-store".to_owned()),
        ],
        body,
    )
        .into_response()
}

async fn get_csv(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
) -> Response {
    if let Err(response) = viewer(&state, &headers).await {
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
            attachment(
                "text/csv; charset=utf-8",
                format!("loadcell-oscillation-{stem}.csv"),
                csv(&analysis).into_bytes(),
            )
        }
        Ok(Err(reason)) => error(StatusCode::UNPROCESSABLE_ENTITY, reason),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "The review failed."),
    }
}

/// The ignition reference and burn end of the inputs, for custom runs.
fn reference(inputs: &Inputs) -> Result<(i64, f64), String> {
    let inputs = resolved(inputs);
    burn_reference(inputs.as_ref()).map(|(t0, _, end)| (t0, end))
}

async fn get_zip(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
) -> Response {
    if let Err(response) = viewer(&state, &headers).await {
        return response;
    }
    let (inputs, mut ctx) = match load_inputs(&state, &id).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    let root = crate::recording_export::directory(&state);
    let settings = saved_or_default(&root, &id, &mut ctx);
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let built = tokio::task::spawn_blocking(move || -> Result<(String, Vec<u8>), String> {
        let network = ctx.network.clone();
        let saved_runs = ctx.runs.clone();
        let computed = compute(&inputs, &settings, ctx)?;
        let (t0, end) = reference(&inputs)?;
        let runs: Vec<custom::RunData> = saved_runs
            .iter()
            .filter_map(|r| custom::run(&inputs, network.as_deref(), t0, end, &r.spec).ok())
            .collect();
        let stem = crate::flight_review::export::file_stem(&computed.analysis.label);
        Ok((
            format!("loadcell-fft-{stem}.zip"),
            export::zip(&computed, &runs, now),
        ))
    })
    .await;
    match built {
        Ok(Ok((name, bytes))) => attachment("application/zip", name, bytes),
        Ok(Err(reason)) => error(StatusCode::UNPROCESSABLE_ENTITY, reason),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "The export failed."),
    }
}

/// Runs a custom FFT on a recording.
async fn custom_run(
    state: &Arc<AppState>,
    id: &str,
    spec: custom::RunSpec,
) -> Result<custom::RunData, Response> {
    let (inputs, ctx) = load_inputs(state, id).await?;
    let done = tokio::task::spawn_blocking(move || {
        let (t0, end) = reference(&inputs)?;
        custom::run(&inputs, ctx.network.as_deref(), t0, end, &spec)
    })
    .await;
    match done {
        Ok(Ok(d)) => Ok(d),
        Ok(Err(reason)) => Err(error(StatusCode::UNPROCESSABLE_ENTITY, reason)),
        Err(_) => Err(error(StatusCode::INTERNAL_SERVER_ERROR, "The run failed.")),
    }
}

async fn post_fft(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = viewer(&state, &headers).await {
        return response;
    }
    let spec = match parse_spec(&body) {
        Ok(s) => s,
        Err(response) => return response,
    };
    match custom_run(&state, &id, spec).await {
        Ok(d) => ([(header::CACHE_CONTROL, "no-store")], Json(d.result)).into_response(),
        Err(response) => response,
    }
}

async fn get_fft_csv(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = viewer(&state, &headers).await {
        return response;
    }
    let Some(text) = query.get("spec") else {
        return error(
            StatusCode::BAD_REQUEST,
            "Give the run settings as ?spec=<JSON>.",
        );
    };
    let spec = match parse_spec(text.as_bytes()) {
        Ok(s) => s,
        Err(response) => return response,
    };
    match custom_run(&state, &id, spec).await {
        Ok(d) => {
            let name = format!(
                "fft-run-{}.csv",
                crate::flight_review::export::file_stem(&d.result.label)
            );
            attachment(
                "text/csv; charset=utf-8",
                name,
                custom::csv(&d, &id).into_bytes(),
            )
        }
        Err(response) => response,
    }
}

#[derive(Deserialize)]
struct PlanRequest {
    spec: custom::RunSpec,
    sample_rate_hz: f64,
    samples: usize,
}

async fn post_plan(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = viewer(&state, &headers).await {
        return response;
    }
    let req: PlanRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return error(StatusCode::BAD_REQUEST, format!("Bad plan request: {e}")),
    };
    if req.samples > 1 << 24 {
        return error(StatusCode::BAD_REQUEST, "Too many samples.");
    }
    match tokio::task::spawn_blocking(move || {
        custom::plan(&req.spec, req.sample_rate_hz, req.samples)
    })
    .await
    {
        Ok(Ok(plan)) => Json(plan).into_response(),
        Ok(Err(reason)) => error(StatusCode::UNPROCESSABLE_ENTITY, reason),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "No plan."),
    }
}

async fn put_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
    body: Bytes,
) -> Response {
    let principal = match viewer(&state, &headers).await {
        Ok(p) => p,
        Err(response) => return response,
    };
    if !may_save(&principal) {
        return error(
            StatusCode::FORBIDDEN,
            "Saving a run needs settings permission (an administrator).",
        );
    }
    let spec = match parse_spec(&body) {
        Ok(s) => s,
        Err(response) => return response,
    };
    // Only runs this recording can compute are saved.
    let label = match custom_run(&state, &id, spec.clone()).await {
        Ok(d) => d.result.label,
        Err(response) => return response,
    };
    let actor = principal.username.clone().unwrap_or_default();
    let root = crate::recording_export::directory(&state);
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let saved = {
        let (root, id, actor) = (root.clone(), id.clone(), actor.clone());
        tokio::task::spawn_blocking(move || store::add_run(&root, &id, &spec, &actor, now)).await
    };
    match saved {
        Ok(Ok(runs)) => {
            crate::web::persist_message_db_only(
                &state,
                format!("FFT run \"{label}\" saved with {id} by {actor}."),
            );
            Json(serde_json::json!({ "runs": runs })).into_response()
        }
        Ok(Err(reason)) => error(StatusCode::CONFLICT, reason),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Not saved."),
    }
}

async fn delete_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath((id, run_id)): AxPath<(String, String)>,
) -> Response {
    let principal = match viewer(&state, &headers).await {
        Ok(p) => p,
        Err(response) => return response,
    };
    if !may_save(&principal) {
        return error(
            StatusCode::FORBIDDEN,
            "Removing a run needs settings permission (an administrator).",
        );
    }
    let root = crate::recording_export::directory(&state);
    let done = {
        let (root, id, run_id) = (root.clone(), id.clone(), run_id.clone());
        tokio::task::spawn_blocking(move || store::remove_run(&root, &id, &run_id)).await
    };
    match done {
        Ok(Ok(Some(runs))) => {
            let actor = principal.username.clone().unwrap_or_default();
            crate::web::persist_message_db_only(
                &state,
                format!("FFT run {run_id} of {id} removed by {actor}."),
            );
            Json(serde_json::json!({ "runs": runs })).into_response()
        }
        Ok(Ok(None)) => error(StatusCode::NOT_FOUND, "No such run."),
        Ok(Err(reason)) => error(StatusCode::INTERNAL_SERVER_ERROR, reason),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Not removed."),
    }
}

/// The analysis with the recording's saved settings for its motor export,
/// or None when nothing is saved (or the loaded range holds no burn).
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
        ..Context::default()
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
    const BASE: &str = "/api/flight_review/recording/{id}/oscillation";
    Router::new()
        .route(BASE, get(get_analysis))
        .route(&format!("{BASE}/preview"), post(post_preview))
        .route(&format!("{BASE}/settings"), put(put_settings))
        .route(&format!("{BASE}/export.csv"), get(get_csv))
        .route(&format!("{BASE}/export.zip"), get(get_zip))
        .route(&format!("{BASE}/fft"), post(post_fft))
        .route(&format!("{BASE}/fft.csv"), get(get_fft_csv))
        .route(&format!("{BASE}/runs"), put(put_run))
        .route(
            &format!("{BASE}/runs/{{run}}"),
            axum::routing::delete(delete_run),
        )
        .route("/api/flight_review/fft_plan", post(post_plan))
}
