//! The Simulator's planning values (docs/simulator-runs.md, "Flight setup
//! and Targets"): the Flight setup (the apogee planner's solve for a target
//! apogee, computed and kept here without changing the planner's own plan)
//! and the planning Targets (the fill mass and pressure the Simulator's runs
//! start from).
//!
//! Both are planning labels only. Nothing here writes the station's
//! operational fill targets (`config/fill_targets.json`, which the fill and
//! the launch checks read), its GSE limits or the launch path, and nothing
//! sends a board command. The operational targets are shown next to the
//! planning ones, read-only. A Flight setup result reaches the Targets only
//! through an explicit `PUT /api/sim/targets` ("Use as targets").
use crate::auth::{AuthPrincipal, Permission};
use crate::sim_progress::{self, List, ResultRef, Source, Step, TaskState};
use crate::state::AppState;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) const TARGETS_PATH: &str = "/api/sim/targets";
pub(crate) const FLIGHT_SETUP_PATH: &str = "/api/sim/flight_setup";
const TARGETS_FILE: &str = "planning_targets.json";
const FLIGHT_SETUP_FILE: &str = "flight_setup.json";
/// The limits the Simulator's run form uses for the fill and supercharge.
const FILL_KG: [f64; 2] = [0.1, 50.0];
const PRESSURE_PSI: [f64; 2] = [0.0, 2000.0];
const APOGEE_M: [f64; 2] = [30.0, 30_000.0];

/// The planning fill the Simulator's runs start from.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct PlanningTargets {
    pub fill_mass_kg: f64,
    /// The tank pressure (the supercharge the runs fly).
    pub pressure_psi: f64,
    /// `manual` or `flight_setup` (taken from a Flight setup result).
    #[serde(default = "manual")]
    pub source: String,
    #[serde(default)]
    pub set_ms: i64,
    #[serde(default)]
    pub by: Option<String>,
}

fn manual() -> String {
    "manual".into()
}

fn now_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}

fn dir(state: &AppState) -> PathBuf {
    crate::sim_runs::store::directory(state)
}

fn targets_file(dir: &Path) -> PathBuf {
    dir.join(TARGETS_FILE)
}

fn flight_setup_file(dir: &Path) -> PathBuf {
    dir.join(FLIGHT_SETUP_FILE)
}

/// The planning targets, when set (the Simulator's run defaults read them).
pub(crate) fn planning_targets(state: &AppState) -> Option<PlanningTargets> {
    load_targets(&dir(state))
}

fn load_targets(dir: &Path) -> Option<PlanningTargets> {
    crate::sim_runs::store::read_json::<PlanningTargets>(&targets_file(dir))
        .filter(|t| valid(t.fill_mass_kg, FILL_KG) && valid(t.pressure_psi, PRESSURE_PSI))
}

fn valid(x: f64, [lo, hi]: [f64; 2]) -> bool {
    x.is_finite() && (lo..=hi).contains(&x)
}

/// The station's operational nitrous fill target (read only, for display).
fn operational(state: &AppState) -> Value {
    let cfg = state
        .fill_targets
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    json!({
        "fill_mass_kg": f64::from(cfg.nitrous.target_mass_kg),
        "pressure_psi": f64::from(cfg.nitrous.target_pressure_psi),
    })
}

fn targets_doc(state: &AppState) -> Value {
    json!({
        "format": "gs26.sim_targets",
        "label": "Planning targets",
        "planning": planning_targets(state),
        "operational": operational(state),
        "note": "Planning values for the Simulator only. The station's operational fill targets are separate and are not changed here.",
        "limits": {"fill_mass_kg": FILL_KG, "pressure_psi": PRESSURE_PSI},
    })
}

fn refuse(status: StatusCode, text: impl Into<String>) -> Response {
    (status, Json(json!({"error": text.into()}))).into_response()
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

fn no_store(v: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(v)).into_response()
}

async fn get_targets(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = viewer(&state, &headers).await {
        return r;
    }
    no_store(targets_doc(&state))
}

#[derive(Deserialize)]
struct TargetsBody {
    fill_mass_kg: f64,
    pressure_psi: f64,
    #[serde(default)]
    source: Option<String>,
}

async fn put_targets(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<TargetsBody>,
) -> Response {
    let p = match editor(&state, &headers, "Setting the planning targets").await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if !valid(body.fill_mass_kg, FILL_KG) {
        return refuse(
            StatusCode::BAD_REQUEST,
            format!("The fill must be {} to {} kg.", FILL_KG[0], FILL_KG[1]),
        );
    }
    if !valid(body.pressure_psi, PRESSURE_PSI) {
        return refuse(
            StatusCode::BAD_REQUEST,
            format!(
                "The pressure must be {} to {} psi.",
                PRESSURE_PSI[0], PRESSURE_PSI[1]
            ),
        );
    }
    let targets = PlanningTargets {
        fill_mass_kg: body.fill_mass_kg,
        pressure_psi: body.pressure_psi,
        source: match body.source.as_deref() {
            Some("flight_setup") => "flight_setup".into(),
            _ => manual(),
        },
        set_ms: now_ms(),
        by: p.username.clone(),
    };
    if let Err(e) = crate::sim_runs::store::write_json(&targets_file(&dir(&state)), &targets) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("Not saved: {e}"));
    }
    sim_progress::bump(List::Targets);
    no_store(targets_doc(&state))
}

async fn delete_targets(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = editor(&state, &headers, "Clearing the planning targets").await {
        return r;
    }
    let path = targets_file(&dir(&state));
    if let Err(e) = std::fs::remove_file(&path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Not cleared: {e}"),
        );
    }
    sim_progress::bump(List::Targets);
    no_store(targets_doc(&state))
}

/// One Flight setup in progress at a time.
static SOLVING: AtomicBool = AtomicBool::new(false);

fn flight_setup_doc(state: &AppState) -> Value {
    json!({
        "format": "gs26.sim_flight_setup",
        "label": "Flight setup",
        "result": crate::sim_runs::store::read_json::<Value>(&flight_setup_file(&dir(state))),
        "running": SOLVING.load(Ordering::SeqCst),
        "limits": {"target_apogee_m": APOGEE_M},
        "note": "A planning solve: the planner's own plan and the station's fill targets are not changed.",
    })
}

async fn get_flight_setup(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = viewer(&state, &headers).await {
        return r;
    }
    no_store(flight_setup_doc(&state))
}

#[derive(Deserialize)]
struct SolveBody {
    target_apogee_m: f64,
}

/// What a Flight setup keeps of the planner's solution.
fn summary(target: f64, solution: &crate::apogee_planner::solver::Solution) -> Value {
    json!({
        "status": solution.status,
        "target_apogee_m": target,
        "fill_mass_kg": solution.fill_mass_kg,
        "supercharge_psi": solution.supercharge_psi,
        "apogee_m": solution.apogee_m,
        "apogee_band_m": solution.apogee_band_m,
        "apogee_band_confidence": solution.apogee_band_confidence,
        "max_achievable_apogee_m": solution.max_achievable_apogee_m,
        "min_achievable_apogee_m": solution.min_achievable_apogee_m,
        "rail_exit_mps": solution.rail_exit_mps,
        "max_mach": solution.max_mach,
        "time_to_apogee_s": solution.time_to_apogee_s,
        "burnout_s": solution.burnout_s,
        "drift_m": solution.drift_m,
        "drift_bearing_deg": solution.drift_bearing_deg,
        "impulse_ns": solution.impulse_ns,
        "warnings": solution.warnings,
    })
}

/// The solve itself, on a blocking thread: the planner's inputs as they are
/// now with the target replaced. Returns the stored result.
pub(crate) fn solve(
    state: &AppState,
    task: &str,
    target: f64,
    by: Option<String>,
) -> Result<Value, String> {
    sim_progress::progress(task, Step::stage("Collecting the planner's inputs", 0.1));
    let mut prepared =
        crate::apogee_planner::compute::prepare_with(state, None).map_err(|(_, why)| why)?;
    prepared.input.target_m = target;
    sim_progress::progress(task, Step::stage("Solving fill and supercharge", 0.3));
    let solution = crate::apogee_planner::solver::solve(&prepared.input);
    sim_progress::progress(task, Step::stage("Saving", 0.95));
    let doc = json!({
        "id": task,
        "computed_ms": now_ms(),
        "by": by,
        "vehicle": prepared.vehicle_source,
        "solution": summary(target, &solution),
    });
    crate::sim_runs::store::write_json(&flight_setup_file(&dir(state)), &doc)
        .map_err(|e| format!("Not saved: {e}"))?;
    Ok(doc)
}

async fn post_flight_setup(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<SolveBody>,
) -> Response {
    let p = match editor(&state, &headers, "Computing a Flight setup").await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if !valid(body.target_apogee_m, APOGEE_M) {
        return refuse(
            StatusCode::BAD_REQUEST,
            format!(
                "The target apogee must be {} to {} m.",
                APOGEE_M[0], APOGEE_M[1]
            ),
        );
    }
    if SOLVING.swap(true, Ordering::SeqCst) {
        return refuse(
            StatusCode::CONFLICT,
            "A Flight setup is already being computed.",
        );
    }
    let task = format!("planner:{}", now_ms());
    let label = format!("Flight setup for {:.0} m", body.target_apogee_m);
    sim_progress::start(
        &task,
        Source::Planner,
        "flight_setup",
        &label,
        p.username.clone(),
        None,
    );
    sim_progress::progress(&task, Step::stage("Starting", 0.02));
    let (st, id, by, target) = (
        state.clone(),
        task.clone(),
        p.username.clone(),
        body.target_apogee_m,
    );
    tokio::task::spawn_blocking(move || {
        let out =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| solve(&st, &id, target, by)));
        // Not running any more before the end is announced: a page that
        // reads the Flight setup on the end sees it finished.
        SOLVING.store(false, Ordering::SeqCst);
        match out {
            Ok(Ok(_)) => sim_progress::end(
                &id,
                TaskState::Finished,
                None,
                Some(ResultRef {
                    kind: "flight_setup",
                    id: id.clone(),
                }),
            ),
            Ok(Err(why)) => sim_progress::end(&id, TaskState::Failed, Some(why), None),
            Err(_) => sim_progress::end(
                &id,
                TaskState::Failed,
                Some("The planner stopped with an internal error.".into()),
                None,
            ),
        }
        sim_progress::bump(List::FlightSetup);
    });
    (StatusCode::ACCEPTED, Json(json!({"task": task}))).into_response()
}

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            TARGETS_PATH,
            get(get_targets).put(put_targets).delete(delete_targets),
        )
        .route(
            FLIGHT_SETUP_PATH,
            get(get_flight_setup).post(post_flight_setup),
        )
}

#[cfg(test)]
#[path = "sim_planning_tests.rs"]
mod tests;
