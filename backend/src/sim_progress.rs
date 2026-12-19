//! Live progress of every simulation the station computes: the Simulator's
//! runs (with their landing dispersion), FlightForge tasks through the
//! station's adapter (flights, refines) and the planner's Flight setup solve
//! (docs/simulator-runs.md, "Progress").
//!
//! One registry holds the tasks in progress and the few that ended lately,
//! so a page that opens or reconnects sees how a run ended. It is served by
//! `GET /api/sim/progress` and pushed over the WebSocket as that route's
//! `Resource` (`resource_push`: the snapshot of a new connection, then every
//! change, always the newest). `revisions` count changes to the
//! lists the Simulator pages show (runs, recordings, refined values,
//! planning targets, the Flight setup result): a page re-reads a list when its count moves, so
//! nothing polls.
//!
//! Safety: this is bookkeeping. Nothing here sends a command or changes the
//! station; Cancel only stops a computation (a run, a FlightForge task).
use crate::auth::Permission;
use crate::state::AppState;
use axum::{
    Json, Router,
    extract::{Path as UrlPath, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Serialize;
use serde_json::json;
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) const FORMAT: &str = "gs26.sim_progress";
/// Ended tasks stay listed this long, so the result shows after a reconnect.
pub(crate) const KEEP_ENDED_MS: i64 = 15 * 60 * 1000;
/// At most this many ended tasks stay listed.
pub(crate) const KEEP_ENDED: usize = 8;
/// Progress-only changes are published at most this often per task.
pub(crate) const MIN_PUBLISH_MS: i64 = 200;

/// Where a task runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Source {
    /// The Simulator's own runs (`/api/sim/runs`), dispersion included.
    SimRun,
    /// A FlightForge task through the station's worker adapter.
    Flightforge,
    /// The apogee planner's solve (Flight setup).
    Planner,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskState {
    Queued,
    Running,
    Finished,
    Failed,
    Cancelled,
    /// The station or FlightForge restarted while it ran.
    Interrupted,
}

impl TaskState {
    pub(crate) fn ended(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }
}

/// What a finished task made: open it with this.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ResultRef {
    /// `sim_run`, `refine`, `flight_setup`, `ff_flight` (a FlightForge flight
    /// of a run) or `motor_refine` (a motor burnt with chosen factors).
    pub kind: &'static str,
    pub id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Task {
    /// `run:<sim run id>`, `ff:<FlightForge task>` or `plan:<n>`.
    pub id: String,
    pub source: Source,
    /// `flight`, `ground_test`, `refine`, `manual_refine`, `flight_setup`.
    pub kind: String,
    pub label: String,
    pub state: TaskState,
    /// What it does now, in plain words ("Landing dispersion").
    pub stage: String,
    pub done: Option<u64>,
    pub total: Option<u64>,
    /// What `done` counts ("flights", "steps").
    pub unit: Option<String>,
    /// 0..1 when known.
    pub fraction: Option<f64>,
    /// Station (network) time, ms.
    pub started_ms: i64,
    pub updated_ms: i64,
    pub ended_ms: Option<i64>,
    /// Seconds left at `updated_ms`, when the progress allows an estimate.
    pub eta_s: Option<f64>,
    /// The station can stop it (`POST /api/sim/progress/{id}/cancel`).
    pub cancellable: bool,
    pub error: Option<String>,
    pub result: Option<ResultRef>,
    pub by: Option<String>,
}

/// Change counts of the lists the Simulator pages show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Revisions {
    pub runs: u64,
    pub recordings: u64,
    pub refined: u64,
    pub targets: u64,
    pub flight_setup: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum List {
    Runs,
    Recordings,
    Refined,
    Targets,
    FlightSetup,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(crate) struct Snapshot {
    pub format: &'static str,
    /// Grows with every published change.
    pub seq: u64,
    pub tasks: Vec<Task>,
    pub revisions: Revisions,
}

/// How a task is stopped: kept beside the registry, never serialized.
pub(crate) type Canceller = Box<dyn Fn() -> bool + Send + Sync>;

#[derive(Default)]
struct Registry {
    tasks: Vec<Task>,
    cancellers: Vec<(String, Arc<Canceller>)>,
    revisions: Revisions,
    seq: u64,
    published_ms: Vec<(String, i64)>,
}

fn registry() -> &'static Mutex<Registry> {
    static REG: OnceLock<Mutex<Registry>> = OnceLock::new();
    REG.get_or_init(Default::default)
}

fn now_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}

fn snapshot_of(reg: &Registry) -> Snapshot {
    Snapshot {
        format: FORMAT,
        seq: reg.seq,
        tasks: reg.tasks.clone(),
        revisions: reg.revisions,
    }
}

/// The registry now (the route's body and the pushed resource).
pub(crate) fn snapshot() -> Snapshot {
    let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    prune(&mut reg, now_ms());
    snapshot_of(&reg)
}

fn prune(reg: &mut Registry, now: i64) {
    reg.tasks
        .retain(|t| t.ended_ms.is_none_or(|end| now - end <= KEEP_ENDED_MS));
    let ended: Vec<usize> = reg
        .tasks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.state.ended())
        .map(|(i, _)| i)
        .collect();
    if ended.len() > KEEP_ENDED {
        // Oldest ended first in insertion order: drop the surplus.
        let drop: Vec<usize> = ended[..ended.len() - KEEP_ENDED].to_vec();
        let mut i = 0;
        reg.tasks.retain(|_| {
            let keep = !drop.contains(&i);
            i += 1;
            keep
        });
    }
    let live: Vec<String> = reg
        .tasks
        .iter()
        .filter(|t| !t.state.ended())
        .map(|t| t.id.clone())
        .collect();
    reg.cancellers.retain(|(id, _)| live.contains(id));
    let ids: Vec<String> = reg.tasks.iter().map(|t| t.id.clone()).collect();
    reg.published_ms.retain(|(id, _)| ids.contains(id));
}

/// Counts a change the push carries (the resource publisher sends the
/// snapshot when it differs from the last one sent).
fn publish(reg: &mut Registry) {
    reg.seq += 1;
    #[cfg(test)]
    tests::record(&snapshot_of(reg));
}

/// Starts (or restarts, for the same id) a task in progress.
pub(crate) fn start(
    id: &str,
    source: Source,
    kind: &str,
    label: &str,
    by: Option<String>,
    cancel: Option<Canceller>,
) {
    let now = now_ms();
    let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    reg.tasks.retain(|t| t.id != id);
    reg.cancellers.retain(|(c, _)| c != id);
    let cancellable = cancel.is_some();
    if let Some(cancel) = cancel {
        reg.cancellers.push((id.to_owned(), Arc::new(cancel)));
    }
    reg.tasks.push(Task {
        id: id.to_owned(),
        source,
        kind: kind.to_owned(),
        label: label.chars().take(120).collect(),
        state: TaskState::Queued,
        stage: "Queued".into(),
        done: None,
        total: None,
        unit: None,
        fraction: Some(0.0),
        started_ms: now,
        updated_ms: now,
        ended_ms: None,
        eta_s: None,
        cancellable,
        error: None,
        result: None,
        by,
    });
    prune(&mut reg, now);
    publish(&mut reg);
}

/// What a progress report says; `None` keeps the earlier value.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Step {
    pub stage: Option<String>,
    pub done: Option<u64>,
    pub total: Option<u64>,
    pub unit: Option<String>,
    pub fraction: Option<f64>,
}

impl Step {
    pub(crate) fn stage(stage: &str, fraction: f64) -> Self {
        Self {
            stage: Some(stage.to_owned()),
            fraction: Some(fraction),
            ..Default::default()
        }
    }
    pub(crate) fn parts(stage: &str, done: u64, total: u64, unit: &str) -> Self {
        Self {
            stage: Some(stage.to_owned()),
            done: Some(done),
            total: Some(total),
            unit: Some(unit.to_owned()),
            fraction: (total > 0).then(|| done as f64 / total as f64),
        }
    }
}

/// The estimate of the time left: only once a twentieth is done and a
/// second has passed (earlier guesses swing too much to show).
pub(crate) fn eta(fraction: Option<f64>, elapsed_ms: i64) -> Option<f64> {
    let f = fraction?;
    (f.is_finite() && (0.05..1.0).contains(&f) && elapsed_ms >= 1000)
        .then(|| (elapsed_ms as f64 / 1000.0) * (1.0 - f) / f)
        .map(|s| (s * 10.0).round() / 10.0)
}

/// Reports progress of a task in progress (ignored once it ended).
pub(crate) fn progress(id: &str, step: Step) {
    let now = now_ms();
    let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    let Some(t) = reg.tasks.iter_mut().find(|t| t.id == id) else {
        return;
    };
    if t.state.ended() {
        return;
    }
    let stage_changed = step.stage.as_ref().is_some_and(|s| *s != t.stage);
    let state_changed = t.state != TaskState::Running;
    t.state = TaskState::Running;
    if let Some(s) = step.stage {
        t.stage = s;
    }
    if step.total.is_some() {
        t.done = step.done;
        t.total = step.total;
        t.unit = step.unit;
    }
    if let Some(f) = step.fraction.filter(|f| f.is_finite()) {
        // Progress never goes backwards inside one task.
        t.fraction = Some(f.clamp(t.fraction.unwrap_or(0.0), 1.0));
    }
    t.updated_ms = now;
    t.eta_s = eta(t.fraction, now - t.started_ms);
    let last = reg
        .published_ms
        .iter()
        .find(|(p, _)| p == id)
        .map(|(_, ms)| *ms);
    if stage_changed || state_changed || last.is_none_or(|ms| now - ms >= MIN_PUBLISH_MS) {
        reg.published_ms.retain(|(p, _)| p != id);
        reg.published_ms.push((id.to_owned(), now));
        publish(&mut reg);
    }
}

/// Ends a task: finished (with what it made), failed, cancelled or
/// interrupted, with the reason in plain words.
pub(crate) fn end(id: &str, state: TaskState, error: Option<String>, result: Option<ResultRef>) {
    let now = now_ms();
    let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    let Some(t) = reg.tasks.iter_mut().find(|t| t.id == id) else {
        return;
    };
    if t.state.ended() {
        return;
    }
    t.state = if state.ended() {
        state
    } else {
        TaskState::Finished
    };
    t.stage = match t.state {
        TaskState::Finished => "Finished",
        TaskState::Failed => "Failed",
        TaskState::Cancelled => "Cancelled",
        _ => "Interrupted",
    }
    .into();
    if t.state == TaskState::Finished {
        t.fraction = Some(1.0);
    }
    t.error = error;
    t.result = result;
    t.updated_ms = now;
    t.ended_ms = Some(now);
    t.eta_s = None;
    t.cancellable = false;
    #[cfg(test)]
    ended_rows()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.to_owned(), t.clone());
    prune(&mut reg, now);
    publish(&mut reg);
}

/// Tests only: every task's row as it ended, by id. The registry keeps the
/// newest few ended rows, and tests running at the same time end many tasks,
/// so a test reads its own task's end here instead.
#[cfg(test)]
fn ended_rows() -> &'static Mutex<std::collections::HashMap<String, Task>> {
    static ENDED: OnceLock<Mutex<std::collections::HashMap<String, Task>>> = OnceLock::new();
    ENDED.get_or_init(Default::default)
}

/// Tests only: task `id`'s row as it ended, if it has ended.
#[cfg(test)]
pub(crate) fn ended_row(id: &str) -> Option<Task> {
    ended_rows()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .cloned()
}

/// Counts a change of a list the pages show and pushes it.
pub(crate) fn bump(list: List) {
    let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    let r = &mut reg.revisions;
    match list {
        List::Runs => r.runs += 1,
        List::Recordings => r.recordings += 1,
        List::Refined => r.refined += 1,
        List::Targets => r.targets += 1,
        List::FlightSetup => r.flight_setup += 1,
    }
    publish(&mut reg);
}

/// Asks a task in progress to stop. `Err`: no such task, or it cannot be
/// stopped from the station.
pub(crate) fn cancel(id: &str) -> Result<(), (StatusCode, String)> {
    let canceller = {
        let reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        let Some(task) = reg.tasks.iter().find(|t| t.id == id) else {
            return Err((StatusCode::NOT_FOUND, "No such simulation.".into()));
        };
        if task.state.ended() {
            return Err((
                StatusCode::CONFLICT,
                "The simulation has already ended.".into(),
            ));
        }
        reg.cancellers
            .iter()
            .find(|(c, _)| c == id)
            .map(|(_, f)| f.clone())
    };
    let Some(canceller) = canceller else {
        return Err((
            StatusCode::CONFLICT,
            "This simulation cannot be stopped; it ends by itself in a moment.".into(),
        ));
    };
    if canceller() {
        Ok(())
    } else {
        Err((
            StatusCode::CONFLICT,
            "The simulation has already ended.".into(),
        ))
    }
}

fn error((status, text): (StatusCode, String)) -> Response {
    (status, Json(json!({"error": text}))).into_response()
}

/// `GET /api/sim/progress` (view data): the snapshot the pushes carry.
async fn get_progress(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return r;
    }
    ([(header::CACHE_CONTROL, "no-store")], Json(snapshot())).into_response()
}

/// `POST /api/sim/progress/{id}/cancel` (send commands, as starting one).
async fn post_cancel(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let p = match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if !crate::sim_runs::may_edit(&p) {
        return error((
            StatusCode::FORBIDDEN,
            "Stopping a simulation needs permission to send commands (operator or administrator)."
                .into(),
        ));
    }
    match tokio::task::spawn_blocking(move || cancel(&id)).await {
        Ok(Ok(())) => (StatusCode::ACCEPTED, Json(json!({"ok": true}))).into_response(),
        Ok(Err(e)) => error(e),
        Err(_) => error((StatusCode::INTERNAL_SERVER_ERROR, "Cancel failed.".into())),
    }
}

pub(crate) const PATH: &str = "/api/sim/progress";

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(PATH, get(get_progress))
        .route("/api/sim/progress/{id}/cancel", post(post_cancel))
}

/// Reports the landing dispersion's flights done (`done`, `total`).
pub(crate) type DispersionHook = Arc<dyn Fn(u64, u64) + Send + Sync>;

thread_local! {
    static DISPERSION: std::cell::RefCell<Option<DispersionHook>> = const { std::cell::RefCell::new(None) };
}

/// Runs `f` with `hook` receiving the dispersion progress of the flight plans
/// computed on this thread (the Simulator's run), then removes it.
pub(crate) fn with_dispersion_hook<T>(hook: DispersionHook, f: impl FnOnce() -> T) -> T {
    DISPERSION.with(|h| *h.borrow_mut() = Some(hook));
    let out = f();
    DISPERSION.with(|h| *h.borrow_mut() = None);
    out
}

/// The hook of the computation on this thread, if it reports one.
pub(crate) fn dispersion_hook() -> Option<DispersionHook> {
    DISPERSION.with(|h| h.borrow().clone())
}

#[cfg(test)]
#[path = "sim_progress/tests.rs"]
pub(crate) mod tests;
