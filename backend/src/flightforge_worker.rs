//! The station's FlightForge worker adapter (docs/flightforge-worker.md).
//!
//! FlightForge stays a separate program: the station starts the worker that
//! `flightforge station` `describe` names (its `worker.arguments`), checks it
//! with `system.hello`, and passes on only the calls its own features need:
//! `blob.put`, `flight.submit` (coupled with a motor package from API 1.10),
//! `flights.refine`, `fires.adapt` (by hand, API 1.9), `task.watch`,
//! `task.get` and `task.cancel`. Each feature records the worker API it needs; an older
//! worker leaves that feature off with the reason. Task progress goes to the
//! station's simulation progress (`/api/sim/progress`, id `ff:<task>`).
//!
//! The worker computes nothing without `system.allow`: the station sends it
//! every few seconds while a task runs, with one core when the station is
//! at Startup, Idle or Landed (or its data is simulated) and none otherwise,
//! so a computation never competes with a fill, a launch or a flight. The one
//! exception is the live flight on the pad (`live`, a setting that is off by
//! default): during the fill it gets one core while it is the only task.
pub(crate) mod coupled;
pub(crate) mod flight_form;
pub(crate) mod limits;
pub(crate) mod live;
pub(crate) mod live_measured;
#[cfg(test)]
mod load_bench;
pub(crate) mod refine;
mod routes;
pub(crate) mod rpc;

pub(crate) use routes::routes;

use crate::state::AppState;
use rpc::{Connection, Problem};
use serde_json::{Value, json};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// The label of a live flight's motor in the in-flight prediction.
pub(crate) const LIVE_LABEL_PREFIX: &str = "Live FlightForge flight";

/// The worker API this station is built for.
pub(crate) const API_MAJOR: u64 = 1;
pub(crate) const API_MIN_MINOR: u64 = 6;
/// How long `system.allow` stays valid; sent again every [`ALLOW_EVERY`].
const ALLOW_VALID_S: f64 = 10.0;
const ALLOW_EVERY: Duration = Duration::from_secs(4);
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// A station feature that uses the worker: what it needs of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Feature {
    pub id: &'static str,
    pub label: &'static str,
    /// The worker API minor (of major 1) it needs.
    pub needs_minor: u64,
    pub needs_capabilities: &'static [&'static str],
}

/// Every feature and the worker it needs (docs/flightforge-worker.md).
pub(crate) const FEATURES: &[Feature] = &[
    Feature {
        id: "progress",
        label: "Live progress of FlightForge tasks",
        needs_minor: 6,
        needs_capabilities: &["tasks"],
    },
    Feature {
        id: "refine",
        label: "Refine a simulated flight to a recording",
        needs_minor: 8,
        needs_capabilities: &["tasks", "flight_simple", "flight_refine"],
    },
    Feature {
        id: "manual_refine",
        label: "Fly chosen drag and mass values",
        needs_minor: 8,
        needs_capabilities: &["tasks", "flight_simple"],
    },
    Feature {
        id: "manual_motor_refine",
        label: "Burn the motor with chosen factors",
        needs_minor: 9,
        needs_capabilities: &["tasks", "fires", "adapt"],
    },
    Feature {
        id: "coupled_flight",
        label: "Burn the motor in flight (thrust with the air pressure along the climb)",
        needs_minor: 10,
        needs_capabilities: &["tasks", "flight_simple", "coupled_flight"],
    },
    Feature {
        id: "targets",
        label: "Reach a target apogee (find the fill)",
        needs_minor: 10,
        needs_capabilities: &["tasks", "targets", "coupled_flight"],
    },
    Feature {
        id: "target_vary",
        label: "Solve a target for the nitrogen, or both",
        needs_minor: 14,
        needs_capabilities: &["tasks", "targets", "target_vary"],
    },
];

/// What `system.hello` answered.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Hello {
    pub program: String,
    pub api: String,
    pub commit: String,
    pub capabilities: Vec<String>,
}

impl Hello {
    pub(crate) fn from(v: &Value) -> Self {
        let text = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
        Self {
            program: text("program"),
            api: text("api"),
            commit: text("commit"),
            capabilities: v["capabilities"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|c| c.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// (major, minor) of `api` ("1.8").
    pub(crate) fn version(&self) -> Option<(u64, u64)> {
        let (a, b) = self.api.split_once('.')?;
        Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
    }

    /// None when `f` is available, else why not.
    pub(crate) fn missing(&self, f: &Feature) -> Option<String> {
        match self.version() {
            Some((API_MAJOR, minor)) if minor >= f.needs_minor => {}
            _ => {
                return Some(format!(
                    "Needs FlightForge's worker API {API_MAJOR}.{} or newer; this FlightForge has {}.",
                    f.needs_minor,
                    if self.api.is_empty() {
                        "none"
                    } else {
                        &self.api
                    }
                ));
            }
        }
        let lacking: Vec<&str> = f
            .needs_capabilities
            .iter()
            .copied()
            .filter(|c| !self.capabilities.iter().any(|h| h == c))
            .collect();
        (!lacking.is_empty()).then(|| format!("This FlightForge lacks {}.", lacking.join(", ")))
    }
}

/// A running worker.
pub(crate) struct Worker {
    pub conn: Arc<Connection>,
    pub hello: Hello,
    child: Option<Mutex<Child>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.conn.close();
        if let Some(child) = &self.child {
            let mut c = child.lock().unwrap_or_else(|e| e.into_inner());
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// How the station starts a worker; tests replace it with a made-up one.
pub(crate) type Starter = Arc<dyn Fn() -> Result<Worker, String> + Send + Sync>;

struct Slot {
    worker: Option<Arc<Worker>>,
    starter: Option<Starter>,
    /// Why the worker could not start (the last try).
    last_error: Option<String>,
    /// FlightForge tasks in progress, with the station's progress id.
    active: Vec<(String, String)>,
    allow_running: bool,
}

fn slot() -> &'static Mutex<Slot> {
    static SLOT: OnceLock<Mutex<Slot>> = OnceLock::new();
    SLOT.get_or_init(|| {
        Mutex::new(Slot {
            worker: None,
            starter: None,
            last_error: None,
            active: Vec::new(),
            allow_running: false,
        })
    })
}

fn lock() -> std::sync::MutexGuard<'static, Slot> {
    slot().lock().unwrap_or_else(|e| e.into_inner())
}

/// The progress id of FlightForge task `task`.
pub(crate) fn progress_id(task: &str) -> String {
    format!("ff:{task}")
}

/// Passes a task's event to the station's progress registry.
pub(crate) fn on_event(params: &Value) {
    let Some(task) = params["task"].as_str() else {
        return;
    };
    let Some(id) = lock()
        .active
        .iter()
        .find(|(t, _)| t == task)
        .map(|(_, p)| p.clone())
    else {
        return;
    };
    let total = params["total"].as_u64().filter(|t| *t > 0);
    let done = params["done"].as_u64();
    let stage = params["stage"].as_str().map(stage_label);
    let state = params["state"].as_str().unwrap_or("running");
    if state == "running" || state == "queued" {
        crate::sim_progress::progress(
            &id,
            crate::sim_progress::Step {
                stage,
                done,
                total,
                unit: params["unit"].as_str().map(str::to_owned),
                // The station's row spans several FlightForge tasks: its
                // fraction follows the station's stages, the parts FlightForge's.
                fraction: None,
            },
        );
    }
}

/// FlightForge's one-word stage in plain words.
pub(crate) fn stage_label(stage: &str) -> String {
    match stage {
        "queued" => "Waiting for FlightForge".into(),
        "running" => "Running".into(),
        "flying" => "Flying the model".into(),
        "fitting" => "Fitting to the recording".into(),
        "analysing" => "Analysing".into(),
        "burning" => "Burning the motor".into(),
        "finished" => "Finished".into(),
        "failed" => "Failed".into(),
        "cancelled" => "Cancelled".into(),
        other => {
            let mut s = other.replace('_', " ");
            if let Some(c) = s.get_mut(0..1) {
                c.make_ascii_uppercase();
            }
            s
        }
    }
}

/// Starts the real worker: `describe`'s `worker.arguments` with `{DATA}`
/// replaced by the FlightForge data folder, then `system.hello`.
fn start_real() -> Result<Worker, String> {
    let cfg = crate::motor_provider::Config::from_env();
    if !cfg.program.is_file() {
        return Err("FlightForge is not installed on this station.".into());
    }
    let describe = crate::motor_provider::flightforge::call(
        &cfg,
        &crate::motor_provider::flightforge::request("describe"),
        Duration::from_secs(10).min(cfg.timeout),
        None,
    )?;
    let worker = &describe["worker"];
    let args: Vec<String> = worker["arguments"]
        .as_array()
        .ok_or("This FlightForge has no worker (an older release).")?
        .iter()
        .filter_map(|a| a.as_str())
        .map(|a| a.replace("{DATA}", &cfg.data_dir.display().to_string()))
        .collect();
    let _ = std::fs::create_dir_all(cfg.data_dir.join("worker"));
    let mut command = Command::new(&cfg.program);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    limits::apply(&mut command);
    let mut child = command
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("FlightForge's worker could not be started: {e}"))?;
    let stdin = child.stdin.take().ok_or("no worker input")?;
    let stdout = child.stdout.take().ok_or("no worker output")?;
    let conn = Connection::new(
        Box::new(stdin),
        Box::new(std::io::BufReader::new(stdout)),
        on_event,
    );
    let hello = hello(&conn)?;
    Ok(Worker {
        conn,
        hello,
        child: Some(Mutex::new(child)),
    })
}

/// `system.hello` for the station profile.
pub(crate) fn hello(conn: &Connection) -> Result<Hello, String> {
    let v = conn
        .call(
            "system.hello",
            json!({"client": "groundstation", "api": {"major": API_MAJOR, "min_minor": API_MIN_MINOR}, "profile": "station"}),
            CALL_TIMEOUT,
        )
        .map_err(|p| format!("FlightForge's worker refused the station: {}", p.text))?;
    Ok(Hello::from(&v))
}

/// Wraps an already connected worker (tests' made-up one).
#[cfg(test)]
pub(crate) fn connected(conn: Arc<Connection>) -> Result<Worker, String> {
    let hello = hello(&conn)?;
    Ok(Worker {
        conn,
        hello,
        child: None,
    })
}

/// Replaces how the worker is started (tests); drops the running one.
#[cfg(test)]
pub(crate) fn set_starter(starter: Option<Starter>) {
    let mut s = lock();
    s.worker = None;
    s.starter = starter;
    s.last_error = None;
    s.active.clear();
}

/// The running worker, started when first needed (and again after it exited).
pub(crate) fn worker() -> Result<Arc<Worker>, String> {
    let starter = {
        let s = lock();
        if let Some(w) = s.worker.as_ref().filter(|w| w.conn.alive()) {
            return Ok(w.clone());
        }
        s.starter.clone()
    };
    let started = match starter {
        Some(f) => f(),
        None => start_real(),
    };
    let mut s = lock();
    match started {
        Ok(w) => {
            let w = Arc::new(w);
            s.worker = Some(w.clone());
            s.last_error = None;
            Ok(w)
        }
        Err(e) => {
            s.worker = None;
            s.last_error = Some(e.clone());
            Err(e)
        }
    }
}

/// The worker for feature `id`, or why the station cannot offer it.
pub(crate) fn for_feature(id: &str) -> Result<Arc<Worker>, String> {
    let f = FEATURES
        .iter()
        .find(|f| f.id == id)
        .expect("a known feature");
    let w = worker()?;
    match w.hello.missing(f) {
        None => Ok(w),
        Some(why) => Err(why),
    }
}

/// `GET /api/flightforge/worker`: the worker, its API and each feature.
pub(crate) fn status_doc() -> Value {
    let started = worker();
    let (hello, error) = match &started {
        Ok(w) => (Some(w.hello.clone()), None),
        Err(e) => (None, Some(e.clone())),
    };
    let features: Vec<Value> = FEATURES
        .iter()
        .map(|f| {
            let reason = match &hello {
                Some(h) => h.missing(f),
                None => error.clone(),
            };
            json!({"id": f.id, "label": f.label, "needs_api": format!("{API_MAJOR}.{}", f.needs_minor),
                   "needs_capabilities": f.needs_capabilities, "available": reason.is_none(), "reason": reason})
        })
        .collect();
    json!({
        "format": "gs26.flightforge_worker",
        "running": hello.is_some(),
        "program": hello.as_ref().map(|h| h.program.clone()),
        "api": hello.as_ref().map(|h| h.api.clone()),
        "commit": hello.as_ref().map(|h| h.commit.clone()),
        "capabilities": hello.as_ref().map(|h| h.capabilities.clone()).unwrap_or_default(),
        "reason": error,
        "features": features,
    })
}

/// Whether the station lets the worker compute now: (cores, reason when none).
pub(crate) fn allowance(state: &AppState) -> (u64, Option<&'static str>) {
    let n = state.local_flight_state_snapshot().network();
    let live_only = only_live_tasks() && crate::sim_weather::live_flightforge(state);
    allowance_for(n, crate::firmware_sim_mode::data_simulated(), live_only)
}

/// The decision behind [`allowance`]: Launch and Aborted get no core for any
/// FlightForge task, whatever the data (simulated data, the FlightSim
/// runtime, the live flight). Otherwise simulated data gets one core, and
/// the live flight (its setting on, the only task) one low-priority core in
/// every phase it runs in (docs/flightforge-worker.md, "Live flight").
fn allowance_for(
    n: crate::types::NetworkFlightState,
    simulated: bool,
    live_only: bool,
) -> (u64, Option<&'static str>) {
    use crate::types::NetworkFlightState as N;
    match n {
        // First, before any exception below.
        N::Launch => (0, Some("The vehicle is launching.")),
        N::Aborted => (0, Some("The station is aborted.")),
        _ if simulated || (live::runs_in(n) && live_only) => (1, None),
        N::Startup | N::Idle | N::Landed => (1, None),
        N::Fill => (0, Some("The station is filling.")),
        N::Armed => (0, Some("The vehicle is armed for launch.")),
        N::InFlight => (0, Some("The vehicle is in flight.")),
    }
}

/// Whether every FlightForge task in progress is a live flight.
fn only_live_tasks() -> bool {
    let s = lock();
    let live = progress_id(live::ID_PREFIX);
    !s.active.is_empty() && s.active.iter().all(|(_, p)| p.starts_with(&live))
}

/// Sends `system.allow` every few seconds while a FlightForge task runs.
fn ensure_allow_loop(state: Arc<AppState>) {
    {
        let mut s = lock();
        if s.allow_running {
            return;
        }
        s.allow_running = true;
    }
    std::thread::Builder::new()
        .name("flightforge-allow".into())
        .spawn(move || {
            loop {
                let (worker, any) = {
                    let s = lock();
                    (s.worker.clone(), !s.active.is_empty())
                };
                let Some(worker) = worker.filter(|_| any) else {
                    lock().allow_running = false;
                    return;
                };
                let (cores, reason) = allowance(&state);
                let mut params = json!({"heavy": false, "idle": false, "cores": cores, "valid_s": ALLOW_VALID_S});
                if let Some(r) = reason {
                    params["reason"] = json!("station_busy");
                    params["text"] = json!(r);
                }
                let _ = worker.conn.call("system.allow", params, CALL_TIMEOUT);
                std::thread::sleep(ALLOW_EVERY);
            }
        })
        .expect("spawn the allow loop");
}

/// Registers a FlightForge task as in progress (events reach the registry).
pub(crate) fn track(state: &Arc<AppState>, task: &str, progress: &str) {
    lock().active.push((task.to_owned(), progress.to_owned()));
    ensure_allow_loop(state.clone());
}

/// Cancels the FlightForge tasks of station progress row `progress`
/// (`task.cancel`); false when none runs.
pub(crate) fn cancel_progress(progress: &str) -> bool {
    let (worker, tasks) = {
        let s = lock();
        let tasks: Vec<String> = s
            .active
            .iter()
            .filter(|(_, p)| p == progress)
            .map(|(t, _)| t.clone())
            .collect();
        (s.worker.clone(), tasks)
    };
    let Some(worker) = worker else { return false };
    let mut any = false;
    for task in tasks {
        any |= worker
            .conn
            .call("task.cancel", json!({"task": task}), CALL_TIMEOUT)
            .is_ok();
    }
    any
}

/// The canceller of a station row whose work runs as FlightForge tasks.
pub(crate) fn canceller(progress: &str) -> crate::sim_progress::Canceller {
    let progress = progress.to_owned();
    Box::new(move || cancel_progress(&progress))
}

pub(crate) fn untrack(task: &str) {
    lock().active.retain(|(t, _)| t != task);
}

/// A FlightForge task's end: `Ok(result)` when finished.
pub(crate) fn wait_task(
    worker: &Worker,
    task: &str,
    events: &std::sync::mpsc::Receiver<Value>,
    limit: Duration,
) -> Result<Value, (crate::sim_progress::TaskState, Problem)> {
    use crate::sim_progress::TaskState as S;
    let started = std::time::Instant::now();
    loop {
        // An event, or a look at the task after a quiet while.
        let _ = events.recv_timeout(Duration::from_secs(5));
        while events.try_recv().is_ok() {}
        let got = worker
            .conn
            .call("task.get", json!({"task": task}), CALL_TIMEOUT);
        match got {
            Ok(t) => match t["state"].as_str() {
                Some("finished") => return Ok(t["result"].clone()),
                Some("failed") => {
                    let code = t["reason"]["code"].as_str().unwrap_or("failed");
                    let state = if code == "interrupted" {
                        S::Interrupted
                    } else {
                        S::Failed
                    };
                    return Err((
                        state,
                        Problem::new(
                            code,
                            t["reason"]["text"]
                                .as_str()
                                .unwrap_or("FlightForge reported a failure."),
                        ),
                    ));
                }
                Some("cancelled") => {
                    return Err((
                        S::Cancelled,
                        Problem::new("cancelled", "Stopped before it finished."),
                    ));
                }
                _ => {}
            },
            Err(p) if p.code == "worker_gone" => return Err((S::Interrupted, p)),
            Err(_) => {}
        }
        if started.elapsed() > limit {
            let _ = worker
                .conn
                .call("task.cancel", json!({"task": task}), CALL_TIMEOUT);
            return Err((
                S::Failed,
                Problem::new(
                    "timeout",
                    "FlightForge took too long; the task was cancelled.",
                ),
            ));
        }
    }
}

/// Uploads `bytes` as a blob; returns its `sha256:` name.
pub(crate) fn put_blob(worker: &Worker, upload: &str, bytes: &[u8]) -> Result<String, Problem> {
    use base64::Engine;
    let sha = ring::digest::digest(&ring::digest::SHA256, bytes);
    let hex: String = sha.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    let mut blob = None;
    for (n, chunk) in bytes.chunks(512 * 1024).enumerate() {
        let r = worker.conn.call(
            "blob.put",
            json!({"upload": upload, "offset": n * 512 * 1024, "total": bytes.len(), "sha256": hex,
                   "data": base64::engine::general_purpose::STANDARD.encode(chunk)}),
            CALL_TIMEOUT,
        )?;
        blob = r["blob"].as_str().map(str::to_owned).or(blob);
    }
    blob.ok_or_else(|| Problem::new("bad_upload", "FlightForge did not take the file."))
}

/// A FlightForge task id for the station (`t-gs-<ms>-<what>`).
pub(crate) fn task_id(what: &str) -> String {
    let what: String = what
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .take(16)
        .collect();
    format!(
        "t-gs-{}-{what}",
        crate::telemetry_task::get_current_timestamp_ms()
    )
}

#[cfg(test)]
#[path = "flightforge_worker/tests.rs"]
pub(crate) mod tests;
