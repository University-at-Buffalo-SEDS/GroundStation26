//! `/api/flightforge/...`: the worker's status, the refines, the refined
//! values, FlightForge flights of a run and motors burnt by hand
//! (docs/flightforge-worker.md). Viewing needs view_data; starting a
//! refine or keeping refined values needs send_commands; deleting a refine
//! record needs an administrator.
use super::refine::{self, Inputs, Refined};
use super::{coupled, flight_form};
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
            run,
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

pub(crate) const FLIGHTS_PATH: &str = "/api/flightforge/flights";
pub(crate) const MOTOR_PATH: &str = "/api/flightforge/motor_refines";
pub(crate) const FORM_PATH: &str = "/api/flightforge/flight_form";

/// A record without its curves and track (the lists).
fn brief(mut doc: Value) -> Value {
    if let Some(r) = doc.get_mut("result").and_then(|r| r.as_object_mut()) {
        r.remove("curves");
        r.remove("track");
    }
    doc
}

async fn get_flights(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = viewer(&state, &headers).await {
        return r;
    }
    let dir = coupled::flights_dir(&state);
    let flights: Vec<Value> = blocking(move || coupled::list(&dir))
        .await
        .unwrap_or_default()
        .into_iter()
        .map(brief)
        .collect();
    no_store(
        json!({"format": "gs26.flightforge_flights", "label": "SIMULATION", "flights": flights}),
    )
}

async fn get_flight(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Err(r) = viewer(&state, &headers).await {
        return r;
    }
    match coupled::load(&coupled::flights_dir(&state), &id) {
        Some(doc) => no_store(doc),
        None => refuse(StatusCode::NOT_FOUND, "No such FlightForge flight."),
    }
}

/// Whether a run can burn its motor package in flight with this worker, and
/// whether targets (and solving for nitrogen or both) are offered.
fn offer_of(worker: Result<&Arc<super::Worker>, &String>, run: &Value) -> flight_form::Offer {
    let feature = |id: &str| -> Result<(), String> {
        let w = worker.map_err(|e| e.clone())?;
        let f = super::FEATURES.iter().find(|f| f.id == id).expect("known");
        w.hello.missing(f).map_or(Ok(()), Err)
    };
    let package = coupled::package_of(run).map(|_| ()).ok_or_else(|| {
        "This run's motor is not a FlightForge motor package: its pad thrust curve flies."
            .to_owned()
    });
    let can_couple = feature("coupled_flight").and(package);
    flight_form::Offer {
        run: run.clone(),
        targets: feature("targets"),
        vary_more: feature("target_vary"),
        can_couple,
    }
}

#[derive(Deserialize)]
struct FormQuery {
    run_id: String,
}

fn flight_run(state: &AppState, id: &str) -> Result<Value, Response> {
    let runs = crate::sim_runs::store::directory(state);
    let Some(run) = crate::sim_runs::store::load(&runs, id) else {
        return Err(refuse(StatusCode::NOT_FOUND, "No such sim run."));
    };
    if run["kind"] != "flight" || run["status"] != "done" {
        return Err(refuse(
            StatusCode::CONFLICT,
            "Only a finished flight run can be flown.",
        ));
    }
    Ok(run)
}

/// `GET /api/flightforge/flight_form?run_id=`: the New flight form for a run.
async fn get_form(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<FormQuery>,
) -> Response {
    if let Err(r) = viewer(&state, &headers).await {
        return r;
    }
    let run = match flight_run(&state, &q.run_id) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let st = state.clone();
    match blocking(move || {
        let w = super::worker();
        let offer = offer_of(w.as_ref(), &run);
        flight_form::describe(&st, offer, refine::now_ms())
    })
    .await
    {
        Some(doc) => no_store(doc),
        None => refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The form could not be made.",
        ),
    }
}

async fn post_flight(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<flight_form::Request>,
) -> Response {
    let p = match editor(&state, &headers, "Flying a run in FlightForge").await {
        Ok(p) => p,
        Err(r) => return r,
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
    let run = match flight_run(&state, &body.run_id) {
        Ok(r) => r,
        Err(r) => return r,
    };
    if body.name.as_deref().is_some_and(|n| n.chars().count() > 80) {
        return refuse(
            StatusCode::BAD_REQUEST,
            "The flight name is 80 characters at most.",
        );
    }
    let (st, w, r) = (state.clone(), worker.clone(), run.clone());
    let checked = blocking(move || {
        let offer = offer_of(Ok(&w), &r);
        let craft = flight_form::craft_of(&st)?;
        flight_form::check(
            &st,
            &body,
            offer.can_couple,
            craft,
            offer.targets,
            offer.vary_more,
            refine::now_ms(),
        )
        .map(|c| (c, body))
    })
    .await;
    let (checked, body) = match checked {
        Some(Ok(c)) => c,
        Some(Err(why)) => return refuse(StatusCode::BAD_REQUEST, why),
        None => {
            return refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The planner's vehicle could not be read.",
            );
        }
    };
    let basis = coupled::basis_for(&worker, &run, checked.coupled);
    let now = refine::now_ms();
    let id = format!("ffflight-{now}");
    let run_name = run["name"].as_str().unwrap_or(&body.run_id).to_owned();
    let name = body
        .name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| format!("{run_name} in FlightForge"));
    let doc = json!({
        "format": "gs26.flightforge_flight", "id": id, "label": name,
        "simulated": true, "created_ms": now, "by": p.username, "run_id": body.run_id, "run_name": run_name,
        "basis": if matches!(basis, coupled::Basis::Coupled { .. }) { "coupled" } else { "pad_curve" },
        "basis_reason": match &basis { coupled::Basis::PadCurve { reason } => Some(reason.clone()), _ => None },
        "nozzle_flow": checked.nozzle_flow,
        "request": flight_form::request_doc(&checked, &body),
        "program": {"api": worker.hello.api, "program": worker.hello.program, "commit": worker.hello.commit},
        "state": "running", "error": null, "ended_ms": null, "result": null,
    });
    if let Err(e) = coupled::save(&coupled::flights_dir(&state), &doc) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("Not saved: {e}"));
    }
    let progress = super::progress_id(&id);
    sim_progress::start(
        &progress,
        Source::Flightforge,
        "coupled_flight",
        &format!("Fly {name} in FlightForge"),
        p.username.clone(),
        Some(super::canceller(&progress)),
    );
    sim_progress::bump(List::Runs);
    let (st, saved) = (state.clone(), doc.clone());
    tokio::task::spawn_blocking(move || coupled::run_flight(st, worker, saved, run, checked));
    (StatusCode::ACCEPTED, Json(doc)).into_response()
}

/// The FlightForge motors the station offers (their names).
fn offered_motors() -> Vec<String> {
    let offer = crate::motor_provider::status();
    if offer.provider != crate::motor_provider::FLIGHTFORGE {
        return Vec::new();
    }
    offer.motors.into_iter().map(|m| m.file.name).collect()
}

async fn get_motor(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = viewer(&state, &headers).await {
        return r;
    }
    let dir = coupled::motor_dir(&state);
    let records: Vec<Value> = blocking(move || coupled::list(&dir))
        .await
        .unwrap_or_default()
        .into_iter()
        .map(brief)
        .collect();
    let motors = blocking(offered_motors).await.unwrap_or_default();
    no_store(json!({
        "format": "gs26.flightforge_motor_refines", "label": "SIMULATION",
        "factors": coupled::FACTORS.iter().map(|(id, label)| json!({"id": id, "label": label})).collect::<Vec<_>>(),
        "motors": motors, "records": records,
    }))
}

#[derive(Deserialize)]
struct NewMotor {
    motor: String,
    values: Value,
    #[serde(default)]
    fire: Option<String>,
}

async fn post_motor(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<NewMotor>,
) -> Response {
    let p = match editor(&state, &headers, "Burning the motor with chosen factors").await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let values = match coupled::checked_values(&body.values) {
        Ok(v) => v,
        Err(why) => return refuse(StatusCode::BAD_REQUEST, why),
    };
    if !blocking(offered_motors)
        .await
        .unwrap_or_default()
        .contains(&body.motor)
    {
        return refuse(
            StatusCode::BAD_REQUEST,
            "The station's FlightForge offers no such motor.",
        );
    }
    let worker = match blocking(|| super::for_feature("manual_motor_refine")).await {
        Some(Ok(w)) => w,
        Some(Err(why)) => return refuse(StatusCode::SERVICE_UNAVAILABLE, why),
        None => {
            return refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The worker could not be reached.",
            );
        }
    };
    let now = refine::now_ms();
    let id = format!("motorfit-{now}");
    let doc = json!({
        "format": "gs26.flightforge_motor_refine", "id": id, "simulated": true, "created_ms": now, "by": p.username,
        "motor": body.motor, "values": values, "fire": body.fire,
        "state": "running", "error": null, "ended_ms": null, "result": null,
    });
    if let Err(e) = coupled::save(&coupled::motor_dir(&state), &doc) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("Not saved: {e}"));
    }
    let progress = super::progress_id(&id);
    sim_progress::start(
        &progress,
        Source::Flightforge,
        "manual_motor_refine",
        &format!("Burn {} with chosen factors", body.motor),
        p.username.clone(),
        Some(super::canceller(&progress)),
    );
    sim_progress::bump(List::Refined);
    let (st, saved) = (state.clone(), doc.clone());
    tokio::task::spawn_blocking(move || coupled::run_motor(st, worker, saved));
    (StatusCode::ACCEPTED, Json(doc)).into_response()
}

async fn get_motor_one(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Err(r) = viewer(&state, &headers).await {
        return r;
    }
    match coupled::load(&coupled::motor_dir(&state), &id) {
        Some(doc) => no_store(doc),
        None => refuse(StatusCode::NOT_FOUND, "No such motor refine."),
    }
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
        .route(FLIGHTS_PATH, get(get_flights).post(post_flight))
        .route(FORM_PATH, get(get_form))
        .route(&format!("{FLIGHTS_PATH}/{{id}}"), get(get_flight))
        .route(MOTOR_PATH, get(get_motor).post(post_motor))
        .route(&format!("{MOTOR_PATH}/{{id}}"), get(get_motor_one))
}
