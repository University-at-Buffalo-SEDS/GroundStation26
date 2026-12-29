//! `/api/sim/...`: the catalog, the runs (start, progress, stop, edit,
//! delete, export, import), the presets and the settings. Viewing needs
//! view_data; everything that changes a run or starts one needs
//! send_commands, and starting one also needs a simulated station. Deleting
//! runs goes through the station's delete checks (`data_delete`: an
//! administrator, `protected` for a pinned run, audited).
use super::*;
use crate::auth::Permission;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path as UrlPath, State},
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use std::sync::Arc;

fn error((status, text): Refusal) -> Response {
    (status, Json(json!({"error": text}))).into_response()
}

fn wall_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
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
    if !may_edit(&p) {
        return Err(error((
            StatusCode::FORBIDDEN,
            format!("{what} needs permission to send commands (operator or administrator)."),
        )));
    }
    Ok(p)
}

/// A row or document with the live progress of the run in progress; a run
/// left "running" by a restart reads (and is saved) as failed.
fn live(dir: &std::path::Path, mut row: Value) -> Value {
    if row["status"] != "running" {
        return row;
    }
    let id = row["id"].as_str().unwrap_or("").to_string();
    match store::progress_of(&id) {
        Some((p, stage)) => {
            row["progress"] = json!(p);
            row["stage"] = json!(stage);
        }
        None => {
            if let Some(mut doc) = store::load(dir, &id) {
                doc["status"] = json!("failed");
                doc["error"] = json!("The station restarted during the run.");
                let _ = store::save(dir, &doc);
            }
            row["status"] = json!("failed");
            row["error"] = json!("The station restarted during the run.");
        }
    }
    row
}

async fn get_catalog(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = viewer(&state, &headers).await {
        return r;
    }
    // The refusal reads the station's mode on this thread.
    let gate = gate();
    let st = state.clone();
    // A test's pinned firmware-sim build check (contract fixtures) goes with
    // the work to the blocking thread.
    #[cfg(test)]
    let pinned = crate::firmware_sim_mode::test_support::pinned();
    match tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        let _build = crate::firmware_sim_mode::test_support::adopt(pinned);
        catalog(&st, gate)
    })
    .await
    {
        Ok(c) => ([(header::CACHE_CONTROL, "no-store")], Json(c)).into_response(),
        Err(_) => error((StatusCode::INTERNAL_SERVER_ERROR, "Catalog failed.".into())),
    }
}

async fn get_runs(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = viewer(&state, &headers).await {
        return r;
    }
    let dir = store::directory(&state);
    let body = tokio::task::spawn_blocking(move || {
        let runs: Vec<Value> = store::list(&dir)
            .into_iter()
            .map(|r| live(&dir, r))
            .collect();
        json!({"label": LABEL, "runs": runs, "storage": store::storage(&dir),
               "settings": store::settings(&dir), "running": store::running_id()})
    })
    .await
    .unwrap_or(Value::Null);
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

async fn post_run(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let p = match editor(&state, &headers, "Running a simulation").await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Some(reason) = refusal() {
        return error((StatusCode::CONFLICT, reason));
    }
    let req: SimRequest = if body.is_empty() {
        SimRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(e) => return error(bad(format!("Invalid simulation request: {e}"))),
        }
    };
    if let Err(e) = req.validate() {
        return error(e);
    }
    let now = wall_ms();
    let id = store::new_id(now, &String::from_utf8_lossy(&body));
    if !store::claim(&id) {
        return error((
            StatusCode::CONFLICT,
            "A simulation is already running on this station: wait for it or stop it.".into(),
        ));
    }
    let dir = store::directory(&state);
    let doc = skeleton(&id, now, p.username.clone(), &req);
    if let Err(e) = store::save(&dir, &doc) {
        store::release(&id);
        return error((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("The run was not saved: {e}"),
        ));
    }
    log::info!(
        "{LABEL} run {id} started by {}: {}",
        doc["created_by"].as_str().unwrap_or("?"),
        doc["name"].as_str().unwrap_or("")
    );
    let st = state.clone();
    let reply = store::meta_of(&doc);
    let stop_id = id.clone();
    crate::sim_progress::start(
        &progress_id(&id),
        crate::sim_progress::Source::SimRun,
        req.kind(),
        doc["name"].as_str().unwrap_or("Simulation"),
        p.username.clone(),
        Some(Box::new(move || store::request_stop(&stop_id))),
    );
    crate::sim_progress::bump(crate::sim_progress::List::Runs);
    tokio::task::spawn_blocking(move || finish(&st, doc, &req, now));
    (StatusCode::ACCEPTED, Json(reply)).into_response()
}

/// A new run's document, running.
pub(super) fn skeleton(id: &str, now: i64, by: Option<String>, req: &SimRequest) -> Value {
    let kind = req.kind().to_string();
    json!({
        "format": FORMAT, "version": VERSION, "id": id, "label": LABEL, "simulated": true,
        "engine": if kind == "ground_test" { "flight_predictor + thrust stream" } else { "flight_predictor" },
        "name": req.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| if kind == "ground_test" { "Ground test".into() } else { "Flight".into() }),
        "note": "", "pinned": false, "created_ms": now, "created_by": by,
        "kind": kind, "status": "running", "progress": 0.0, "stage": "Queued", "error": null,
        "request": req, "station_mode": crate::runtime_mode::label(crate::runtime_mode::current()),
        "imported": false, "inputs_summary": "", "headline": null,
    })
}

/// The document with the engine's outcome: done (with the engine's document
/// and the result), stopped (no results) or failed.
pub(super) fn complete(
    mut doc: Value,
    outcome: Result<(Value, Value), Refusal>,
    req: &SimRequest,
    stopped: bool,
) -> Value {
    match outcome {
        _ if stopped => {
            doc["status"] = json!("stopped");
            doc["error"] = json!("Stopped before it finished.");
        }
        Ok((plan, result)) => {
            if req.name.as_ref().is_none_or(|n| n.trim().is_empty())
                && let Some(fill) = plan["inputs"]["fill_kg"].as_f64()
            {
                doc["name"] = json!(format!(
                    "{} {fill:.2} kg",
                    doc["name"].as_str().unwrap_or("Run")
                ));
            }
            doc["inputs_summary"] = json!(req.summary(&plan));
            doc["headline"] = engine::headline(&result);
            doc["preview"] = engine::preview(&result);
            doc["status"] = json!("done");
            // What made the run's motor (provider, version, commit, motor
            // file, grain), kept beside the plan the GET leaves out.
            doc["motor_provider"] = plan["motor_provider"].clone();
            doc["plan"] = plan;
            doc["result"] = result;
        }
        Err((_, e)) => {
            doc["status"] = json!("failed");
            doc["error"] = json!(e);
        }
    }
    doc["progress"] = json!(1.0);
    doc["stage"] = doc["status"].clone();
    doc
}

/// The run's entry in the live progress (`sim_progress`).
pub(crate) fn progress_id(run: &str) -> String {
    format!("run:{run}")
}

/// Share of a flight run's progress spent on the landing dispersion: it
/// runs between "Flying the model" (0.1) and "Modelling the radio link" (0.6).
const DISPERSION_FROM: f64 = 0.1;
const DISPERSION_SPAN: f64 = 0.5;

/// Flies the run and saves its outcome (done, stopped or failed).
fn finish(state: &AppState, doc: Value, req: &SimRequest, now: i64) {
    use crate::sim_progress as live;
    let dir = store::directory(state);
    let id = doc["id"].as_str().unwrap_or("").to_string();
    let task = progress_id(&id);
    let settings = store::settings(&dir);
    let by = doc["created_by"].as_str().map(str::to_owned);
    let progress = |p: f64, stage: &str| {
        store::set_progress(&id, p, stage);
        live::progress(&task, live::Step::stage(stage, p));
    };
    let hook_id = id.clone();
    let hook_task = task.clone();
    let hook: live::DispersionHook = std::sync::Arc::new(move |done, total| {
        let p = DISPERSION_FROM + DISPERSION_SPAN * done as f64 / total.max(1) as f64;
        store::set_progress(&hook_id, p, "Landing dispersion");
        let mut step = live::Step::parts("Landing dispersion", done, total, "flights");
        step.fraction = Some(p);
        live::progress(&hook_task, step);
    });
    let outcome = live::with_dispersion_hook(hook, || {
        engine::run(state, req, by, now, &settings, &progress)
    });
    let doc = complete(doc, outcome, req, store::stop_requested(&id));
    if let Err(e) = store::save(&dir, &doc) {
        log::warn!("{LABEL} run {id} not saved: {e}");
    }
    store::release(&id);
    store::retain(&dir, &settings, now);
    let error = doc["error"].as_str().map(str::to_owned);
    match doc["status"].as_str() {
        Some("done") => live::end(
            &task,
            live::TaskState::Finished,
            None,
            Some(live::ResultRef {
                kind: "sim_run",
                id: id.clone(),
            }),
        ),
        Some("stopped") => live::end(&task, live::TaskState::Cancelled, error, None),
        _ => live::end(&task, live::TaskState::Failed, error, None),
    }
    live::bump(live::List::Runs);
}

/// A finished run computed in place (the contract fixtures): fixed id and
/// time, the engine's document left out as the GET leaves it out.
#[cfg(test)]
pub(crate) fn fixture_run(state: &AppState, id: &str, now: i64, req: &SimRequest) -> Value {
    let settings = store::Settings::default();
    let doc = skeleton(id, now, Some("operator".into()), req);
    let outcome = engine::run(
        state,
        req,
        Some("operator".into()),
        now,
        &settings,
        &|_, _| {},
    );
    let mut doc = complete(doc, outcome, req, false);
    if let Some(o) = doc.as_object_mut() {
        o.remove("plan");
    }
    doc
}

#[cfg(test)]
pub(super) fn finish_for_test(state: &AppState, doc: Value) {
    finish(state, doc, &SimRequest::default(), 1);
}

async fn read(state: &Arc<AppState>, headers: &HeaderMap, id: &str) -> Result<Value, Response> {
    viewer(state, headers).await?;
    if !store::valid_id(id) {
        return Err(error(bad("Invalid run id.")));
    }
    let dir = store::directory(state);
    let id = id.to_string();
    tokio::task::spawn_blocking(move || store::load(&dir, &id).map(|d| live(&dir, d)))
        .await
        .ok()
        .flatten()
        .ok_or_else(|| error((StatusCode::NOT_FOUND, "No such run.".into())))
}

async fn get_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    // The engine's own document (`plan`) only in the `/json` export.
    match read(&state, &headers, &id).await {
        Ok(mut doc) => {
            if let Some(o) = doc.as_object_mut() {
                o.remove("plan");
            }
            ([(header::CACHE_CONTROL, "no-store")], Json(doc)).into_response()
        }
        Err(r) => r,
    }
}

async fn patch_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    Json(change): Json<Value>,
) -> Response {
    if let Err(r) = editor(&state, &headers, "Editing a run").await {
        return r;
    }
    if !store::valid_id(&id) {
        return error(bad("Invalid run id."));
    }
    let dir = store::directory(&state);
    match tokio::task::spawn_blocking(move || store::edit(&dir, &id, &change)).await {
        Ok(Ok(meta)) => {
            crate::sim_progress::bump(crate::sim_progress::List::Runs);
            Json(meta).into_response()
        }
        Ok(Err(e)) => error(e),
        Err(_) => error((StatusCode::INTERNAL_SERVER_ERROR, "Edit failed.".into())),
    }
}

/// `?protected=1`: the confirmation of `POST /api/data/delete`.
#[derive(Deserialize, Default)]
#[serde(default)]
struct DeleteQuery {
    protected: Option<String>,
}

fn yes(v: &Option<String>) -> bool {
    v.as_deref().is_some_and(|v| matches!(v, "1" | "true"))
}

/// One run through the station's delete checks (`data_delete`): the delete
/// permission, a pinned run needs `?protected=1`, a running run is refused,
/// audited.
async fn delete_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    axum::extract::Query(query): axum::extract::Query<DeleteQuery>,
) -> Response {
    let flags = crate::data_delete::Flags {
        protected: yes(&query.protected),
        accepted_fire: false,
    };
    let valid = store::valid_id(&id);
    match crate::data_delete::routes::delete_one(
        &state,
        &headers,
        crate::data_delete::SIM_RUN,
        id.clone(),
        flags,
    )
    .await
    {
        Ok(r) if r.status == "deleted" => Json(json!({"deleted": [id]})).into_response(),
        Ok(r) => crate::data_delete::routes::refusal_response(r, valid),
        Err(response) => response,
    }
}

#[derive(Deserialize)]
struct Ids {
    ids: Vec<String>,
    /// The caller confirmed deleting pinned runs.
    #[serde(default)]
    protected: bool,
}

async fn delete_many(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(ids): Json<Ids>,
) -> Response {
    if ids.ids.len() > crate::data_delete::MAX_ITEMS {
        return error(bad(format!(
            "At most {} runs at a time.",
            crate::data_delete::MAX_ITEMS
        )));
    }
    let items = ids
        .ids
        .iter()
        .map(|id| crate::data_delete::ItemRef {
            kind: crate::data_delete::SIM_RUN.into(),
            id: id.clone(),
        })
        .collect();
    let flags = crate::data_delete::Flags {
        protected: ids.protected,
        accepted_fire: false,
    };
    match crate::data_delete::routes::delete_many(&state, &headers, items, flags).await {
        Ok(results) => {
            let (deleted, kept): (Vec<_>, Vec<_>) =
                results.iter().partition(|p| p.status == "deleted");
            let ids = |v: Vec<&crate::data_delete::Plan>| -> Vec<String> {
                v.into_iter().map(|p| p.id.clone()).collect()
            };
            Json(json!({"deleted": ids(deleted), "not_deleted": ids(kept), "results": results}))
                .into_response()
        }
        Err(response) => response,
    }
}

async fn post_stop(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Err(r) = editor(&state, &headers, "Stopping a run").await {
        return r;
    }
    if store::request_stop(&id) {
        Json(json!({"id": id, "status": "stopping"})).into_response()
    } else {
        error((StatusCode::CONFLICT, "That run is not in progress.".into()))
    }
}

async fn get_json(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    match read(&state, &headers, &id).await {
        Ok(doc) => (
            [
                (header::CONTENT_TYPE, "application/json".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{id}.simulation.json\""),
                ),
            ],
            serde_json::to_vec(&doc).unwrap_or_default(),
        )
            .into_response(),
        Err(r) => r,
    }
}

async fn get_csv(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    match read(&state, &headers, &id).await {
        Ok(doc) if doc["status"] == "done" => (
            [
                (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{id}.simulation.csv\""),
                ),
            ],
            engine::csv(&doc),
        )
            .into_response(),
        Ok(_) => error((StatusCode::CONFLICT, "The run has no results.".into())),
        Err(r) => r,
    }
}

/// The run as a predicted replay recording (a flight plan bundle labelled
/// SIMULATION): the replay view opens it like any recording.
async fn get_bundle(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let doc = match read(&state, &headers, &id).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    let mut plan = doc["plan"].clone();
    if doc["kind"] != "flight" || plan["points"].as_array().is_none_or(Vec::is_empty) {
        return error((
            StatusCode::CONFLICT,
            "Only a finished flight run has a trajectory to replay.".into(),
        ));
    }
    plan["label"] = json!(format!(
        "{LABEL}: {}",
        doc["name"].as_str().unwrap_or("run")
    ));
    plan["simulated"] = json!(true);
    match crate::recording_bundle::build_plan(state, &headers, &plan, wall_ms()).await {
        Ok(bytes) => (
            [
                (
                    header::CONTENT_TYPE,
                    crate::recording_bundle::MEDIA_TYPE.to_owned(),
                ),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{id}.simulation.gsreplay\""),
                ),
                (header::CACHE_CONTROL, "no-store".to_owned()),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => error(e),
    }
}

/// A run exported from a station (`/json`), kept under a new id.
pub(super) fn import_doc(dir: &std::path::Path, body: &[u8], now: i64) -> Result<Value, Refusal> {
    if body.len() > store::MAX_DOC_BYTES {
        return Err(bad("A run file is limited to 16 MB."));
    }
    let mut doc: Value =
        serde_json::from_slice(body).map_err(|e| bad(format!("Not a run file: {e}")))?;
    if doc["format"] != FORMAT {
        return Err(bad(format!("Not a {FORMAT} file.")));
    }
    if doc["version"]
        .as_u64()
        .is_none_or(|v| v > u64::from(VERSION))
    {
        return Err(bad("The run file is from a newer station."));
    }
    if doc["status"] != "done" || !doc["result"]["series"].is_object() {
        return Err(bad("Only a finished run can be imported."));
    }
    let name: String = doc["name"]
        .as_str()
        .unwrap_or("Imported run")
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    let note: String = doc["note"]
        .as_str()
        .unwrap_or("")
        .chars()
        .take(2000)
        .collect();
    let id = store::new_id(now, &name);
    doc["id"] = json!(id);
    doc["name"] = json!(name);
    doc["note"] = json!(note);
    doc["pinned"] = json!(false);
    doc["imported"] = json!(true);
    doc["label"] = json!(LABEL);
    doc["simulated"] = json!(true);
    if doc["created_ms"].as_i64().is_none() {
        doc["created_ms"] = json!(now);
    }
    store::save(dir, &doc).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("The run was not saved: {e}"),
        )
    })?;
    Ok(store::meta_of(&doc))
}

async fn post_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(r) = editor(&state, &headers, "Importing a run").await {
        return r;
    }
    let dir = store::directory(&state);
    match tokio::task::spawn_blocking(move || import_doc(&dir, &body, wall_ms())).await {
        Ok(Ok(meta)) => {
            crate::sim_progress::bump(crate::sim_progress::List::Runs);
            (StatusCode::CREATED, Json(meta)).into_response()
        }
        Ok(Err(e)) => error(e),
        Err(_) => error((StatusCode::INTERNAL_SERVER_ERROR, "Import failed.".into())),
    }
}

async fn get_settings(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = viewer(&state, &headers).await {
        return r;
    }
    let dir = store::directory(&state);
    Json(json!({"settings": store::settings(&dir), "storage": store::storage(&dir)}))
        .into_response()
}

async fn put_settings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(s): Json<store::Settings>,
) -> Response {
    let p = match editor(&state, &headers, "Changing the simulation settings").await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(e) = s.validate() {
        return error(e);
    }
    let dir = store::directory(&state);
    if let Err(e) = store::save_settings(&dir, &s) {
        return error((StatusCode::INTERNAL_SERVER_ERROR, format!("Not saved: {e}")));
    }
    log::info!(
        "{LABEL} settings changed by {}: keep {} days, at most {} runs, landing circle {:.0} m",
        p.username.as_deref().unwrap_or("?"),
        s.keep_days,
        s.max_runs,
        s.landing_radius_m
    );
    let removed = store::retain(&dir, &s, wall_ms());
    Json(json!({"settings": s, "storage": store::storage(&dir), "removed": removed}))
        .into_response()
}

#[derive(Deserialize)]
struct NewPreset {
    name: String,
    request: SimRequest,
}

async fn post_preset(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(p): Json<NewPreset>,
) -> Response {
    if let Err(r) = editor(&state, &headers, "Saving a preset").await {
        return r;
    }
    match store::save_preset(&store::directory(&state), &p.name, &p.request) {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => error(e),
    }
}

async fn delete_preset(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Err(r) = editor(&state, &headers, "Deleting a preset").await {
        return r;
    }
    if store::delete_preset(&store::directory(&state), &id) {
        Json(json!({"deleted": id})).into_response()
    } else {
        error((
            StatusCode::NOT_FOUND,
            "No such saved preset (the station's own cannot be deleted).".into(),
        ))
    }
}

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/sim/catalog", get(get_catalog))
        .route("/api/sim/runs", get(get_runs).post(post_run))
        .route("/api/sim/runs/delete", post(delete_many))
        .route(
            "/api/sim/runs/import",
            post(post_import).layer(DefaultBodyLimit::max(store::MAX_DOC_BYTES + 1024)),
        )
        .route(
            "/api/sim/runs/{id}",
            get(get_run).patch(patch_run).delete(delete_run),
        )
        .route("/api/sim/runs/{id}/stop", post(post_stop))
        .route("/api/sim/runs/{id}/json", get(get_json))
        .route("/api/sim/runs/{id}/csv", get(get_csv))
        .route("/api/sim/runs/{id}/bundle", get(get_bundle))
        .route("/api/sim/settings", get(get_settings).put(put_settings))
        .route("/api/sim/presets", post(post_preset))
        .route(
            "/api/sim/presets/{id}",
            axum::routing::delete(delete_preset),
        )
}
