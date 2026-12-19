//! `/api/flightforge/...`: the worker's status, the refines and the refined
//! values (docs/flightforge-worker.md). Viewing needs view_data; starting a
//! refine or keeping refined values needs send_commands; deleting a refine
//! record needs an administrator.
use super::refine::{self, Inputs, Refined};
use crate::auth::{AuthPrincipal, Permission};
use crate::sim_progress::{self, List, Source};
use crate::state::AppState;
use axum::{
    Json, Router,
    extract::{Path as UrlPath, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

pub(crate) const WORKER_PATH: &str = "/api/flightforge/worker";
pub(crate) const REFINES_PATH: &str = "/api/flightforge/refines";
pub(crate) const REFINED_PATH: &str = "/api/flightforge/refined";

fn refuse(status: StatusCode, text: impl Into<String>) -> Response {
    (status, Json(json!({"error": text.into()}))).into_response()
}

fn no_store(v: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(v)).into_response()
}

async fn viewer(state: &Arc<AppState>, headers: &HeaderMap) -> Result<AuthPrincipal, Response> {
    crate::web::authorize_headers(state, headers, Permission::ViewData).await
}

async fn editor(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    what: &str,
) -> Result<AuthPrincipal, Response> {
    let p = viewer(state, headers).await?;
    if !crate::sim_runs::may_edit(&p) {
        return Err(refuse(
            StatusCode::FORBIDDEN,
            format!("{what} needs permission to send commands (operator or administrator)."),
        ));
    }
    Ok(p)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

async fn get_worker(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = viewer(&state, &headers).await {
        return r;
    }
    match blocking(super::status_doc).await {
        Some(doc) => no_store(doc),
        None => refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The worker status could not be read.",
        ),
    }
}

fn refines_doc(state: &AppState) -> Value {
    let dir = refine::dir(state);
    json!({
        "format": "gs26.flightforge_refines",
        "label": "SIMULATION",
        "refines": refine::list(&dir),
        "refined": refine::read_refined(&dir),
        "limits": {"cd_scale": refine::CD_SCALE, "dry_mass_kg": refine::DRY_MASS_KG},
    })
}

async fn get_refines(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = viewer(&state, &headers).await {
        return r;
    }
    no_store(refines_doc(&state))
}

async fn get_refine(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Err(r) = viewer(&state, &headers).await {
        return r;
    }
    match refine::get(&refine::dir(&state), &id) {
        Some(doc) => no_store(doc),
        None => refuse(StatusCode::NOT_FOUND, "No such refine."),
    }
}

/// The run's motor, the recording's altitude and the vehicle, or why not.
async fn inputs(
    state: &Arc<AppState>,
    run_id: &str,
    recording_id: &str,
    values: (Option<f64>, Option<f64>),
) -> Result<(Inputs, String, String), Response> {
    let runs = crate::sim_runs::store::directory(state);
    let run = crate::sim_runs::store::load(&runs, run_id)
        .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "No such sim run."))?;
    let motor_csv = refine::motor_csv(&run).ok_or_else(|| {
        refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "This sim run has no thrust to fly.",
        )
    })?;
    let loaded =
        crate::flight_review::open_and_load(state, recording_id, &Default::default()).await?;
    let review = loaded.review;
    let measured = review
        .flight
        .as_ref()
        .map(|f| f.altitude_curve.clone())
        .unwrap_or_default();
    let recording_csv = refine::recording_csv(&measured).ok_or_else(|| {
        refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "This recording has no flight altitude to fit.",
        )
    })?;
    let st = state.clone();
    let (vehicle, rail) = blocking(move || refine::vehicle_of(&st, values))
        .await
        .unwrap_or_else(|| Err("The planner's vehicle could not be read.".into()))
        .map_err(|why| refuse(StatusCode::CONFLICT, why))?;
    let run_name = run["name"].as_str().unwrap_or(run_id).to_owned();
    Ok((
        Inputs {
            motor_csv,
            recording_csv,
            measured,
            vehicle,
            rail,
        },
        run_name,
        review.label,
    ))
}

#[derive(Deserialize)]
struct NewRefine {
    recording_id: String,
    run_id: String,
    #[serde(default)]
    fit: Option<Vec<String>>,
}

async fn post_refine(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<NewRefine>,
) -> Response {
    let p = match editor(&state, &headers, "Refining").await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let fit: Vec<String> = body.fit.unwrap_or_else(|| vec!["cd_scale".into()]);
    if fit.is_empty() || fit.len() > 2 || fit.iter().any(|f| f != "cd_scale" && f != "dry_mass_kg")
    {
        return refuse(
            StatusCode::BAD_REQUEST,
            "fit is cd_scale and/or dry_mass_kg.",
        );
    }
    let worker = match blocking(|| super::for_feature("refine")).await {
        Some(Ok(w)) => w,
        Some(Err(why)) => return refuse(StatusCode::SERVICE_UNAVAILABLE, why),
        None => {
            return refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The worker could not be reached.",
            );
        }
    };
    let (inputs, run_name, recording_label) =
        match inputs(&state, &body.run_id, &body.recording_id, (None, None)).await {
            Ok(x) => x,
            Err(r) => return r,
        };
    let now = refine::now_ms();
    let id = format!("refine-{now}");
    let label = format!("{run_name} to {recording_label}");
    let doc = json!({
        "format": "gs26.flightforge_refine",
        "id": id, "label": label, "simulated": true,
        "created_ms": now, "by": p.username,
        "run_id": body.run_id, "run_name": run_name,
        "recording_id": body.recording_id, "recording_label": recording_label,
        "fit": fit, "state": "running", "error": null, "ended_ms": null,
        "vehicle_start": inputs.vehicle,
        "program": {"api": worker.hello.api, "program": worker.hello.program, "commit": worker.hello.commit},
        "result": null, "manual": [],
    });
    let dir = refine::dir(&state);
    if let Err(e) = refine::save(&dir, &doc) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("Not saved: {e}"));
    }
    let progress = super::progress_id(&id);
    sim_progress::start(
        &progress,
        Source::Flightforge,
        "refine",
        &format!("Refine {label}"),
        p.username.clone(),
        Some(super::canceller(&progress)),
    );
    sim_progress::bump(List::Refined);
    let st = state.clone();
    let saved = doc.clone();
    tokio::task::spawn_blocking(move || refine::run_fit(st, worker, saved, inputs));
    (StatusCode::ACCEPTED, Json(doc)).into_response()
}

#[derive(Deserialize)]
struct Manual {
    #[serde(default)]
    cd_scale: Option<f64>,
    #[serde(default)]
    dry_mass_kg: Option<f64>,
}

fn within(x: Option<f64>, [lo, hi]: [f64; 2]) -> bool {
    x.is_none_or(|x| x.is_finite() && (lo..=hi).contains(&x))
}

async fn post_manual(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<Manual>,
) -> Response {
    let p = match editor(&state, &headers, "Refining").await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if body.cd_scale.is_none() && body.dry_mass_kg.is_none() {
        return refuse(StatusCode::BAD_REQUEST, "Give cd_scale and/or dry_mass_kg.");
    }
    if !within(body.cd_scale, refine::CD_SCALE) || !within(body.dry_mass_kg, refine::DRY_MASS_KG) {
        return refuse(StatusCode::BAD_REQUEST, "A value is out of range.");
    }
    let Some(doc) = refine::load(&refine::dir(&state), &id) else {
        return refuse(StatusCode::NOT_FOUND, "No such refine.");
    };
    let worker = match blocking(|| super::for_feature("manual_refine")).await {
        Some(Ok(w)) => w,
        Some(Err(why)) => return refuse(StatusCode::SERVICE_UNAVAILABLE, why),
        None => {
            return refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The worker could not be reached.",
            );
        }
    };
    let values = (body.cd_scale, body.dry_mass_kg);
    let run_id = doc["run_id"].as_str().unwrap_or_default().to_owned();
    let rec_id = doc["recording_id"].as_str().unwrap_or_default().to_owned();
    let (inputs, _, _) = match inputs(&state, &run_id, &rec_id, (None, None)).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let progress = format!("ff:{id}-m{}", refine::now_ms());
    sim_progress::start(
        &progress,
        Source::Flightforge,
        "manual_refine",
        &format!(
            "Try values for {}",
            doc["label"].as_str().unwrap_or("a refine")
        ),
        p.username.clone(),
        Some(super::canceller(&progress)),
    );
    let st = state.clone();
    let task = progress.clone();
    tokio::task::spawn_blocking(move || refine::run_manual(st, worker, doc, inputs, values, task));
    (StatusCode::ACCEPTED, Json(json!({"task": progress}))).into_response()
}

async fn delete_refine(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let p = match viewer(&state, &headers).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if !p.is_admin() {
        return refuse(
            StatusCode::FORBIDDEN,
            "Deleting a refine needs an administrator.",
        );
    }
    let dir = refine::dir(&state);
    let Some(doc) = refine::get(&dir, &id) else {
        return refuse(StatusCode::NOT_FOUND, "No such refine.");
    };
    if doc["state"] == "running" {
        return refuse(StatusCode::CONFLICT, "The refine is still running.");
    }
    if let Err(e) = std::fs::remove_file(dir.join(format!("{id}.json"))) {
        return refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Not deleted: {e}"),
        );
    }
    log::info!(
        "refine {id} deleted by {}",
        p.username.as_deref().unwrap_or("?")
    );
    sim_progress::bump(List::Refined);
    no_store(json!({"deleted": [id]}))
}

async fn get_refined(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = viewer(&state, &headers).await {
        return r;
    }
    no_store(
        json!({"format": "gs26.flightforge_refined", "refined": refine::refined_values(&state)}),
    )
}

#[derive(Deserialize)]
struct Keep {
    refine_id: String,
    /// `fit` (FlightForge's fitted values) or `manual` (a manual try).
    method: String,
    /// The manual try's index in the refine's `manual` list.
    #[serde(default)]
    manual_index: Option<usize>,
}

/// The values a refine offers to keep, by method.
pub(crate) fn values_of(doc: &Value, method: &str, index: Option<usize>) -> Option<Refined> {
    let base =
        |cd: Option<f64>, mass: Option<f64>, cd_s: Option<f64>, mass_s: Option<f64>| Refined {
            label: refine::REFINED_LABEL.into(),
            cd_scale: cd,
            dry_mass_kg: mass,
            cd_scale_sigma: cd_s,
            dry_mass_sigma_kg: mass_s,
            refine_id: doc["id"].as_str().unwrap_or_default().into(),
            method: method.into(),
            recording_id: doc["recording_id"].as_str().unwrap_or_default().into(),
            set_ms: refine::now_ms(),
            by: None,
        };
    let r = match method {
        "fit" => {
            if doc["state"] != "finished" {
                return None;
            }
            let f = &doc["result"]["fitted"];
            base(
                f["cd_scale"]["value"].as_f64(),
                f["dry_mass_kg"]["value"].as_f64(),
                f["cd_scale"]["sigma"].as_f64(),
                f["dry_mass_kg"]["sigma"].as_f64(),
            )
        }
        "manual" => {
            let m = doc["manual"].as_array()?.get(index?)?;
            base(
                m["cd_scale"].as_f64(),
                m["dry_mass_kg"].as_f64(),
                None,
                None,
            )
        }
        _ => return None,
    };
    (r.cd_scale.is_some() || r.dry_mass_kg.is_some()).then_some(r)
}

async fn put_refined(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Keep>,
) -> Response {
    let p = match editor(&state, &headers, "Keeping refined values").await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let dir = refine::dir(&state);
    let Some(doc) = refine::load(&dir, &body.refine_id) else {
        return refuse(StatusCode::NOT_FOUND, "No such refine.");
    };
    let Some(mut values) = values_of(&doc, &body.method, body.manual_index) else {
        return refuse(StatusCode::CONFLICT, "That refine has no values to keep.");
    };
    values.by = p.username.clone();
    if let Err(e) = refine::write_refined(&dir, &values) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("Not saved: {e}"));
    }
    sim_progress::bump(List::Refined);
    no_store(json!({"format": "gs26.flightforge_refined", "refined": values}))
}

async fn delete_refined(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = editor(&state, &headers, "Clearing refined values").await {
        return r;
    }
    if let Err(e) = refine::clear_refined(&refine::dir(&state)) {
        return refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Not cleared: {e}"),
        );
    }
    sim_progress::bump(List::Refined);
    no_store(json!({"format": "gs26.flightforge_refined", "refined": null}))
}

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(WORKER_PATH, get(get_worker))
        .route(REFINES_PATH, get(get_refines).post(post_refine))
        .route(
            &format!("{REFINES_PATH}/{{id}}"),
            get(get_refine).delete(delete_refine),
        )
        .route(&format!("{REFINES_PATH}/{{id}}/manual"), post(post_manual))
        .route(
            REFINED_PATH,
            get(get_refined).put(put_refined).delete(delete_refined),
        )
}
