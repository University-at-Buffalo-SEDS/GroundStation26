use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

/// The registry is the process's: tests that end tasks take turns, so the
/// ended-task limit never drops one a test still reads.
static SERIAL: Mutex<()> = Mutex::new(());

/// Every published snapshot's copy of each task, in publication order.
static HISTORY: Mutex<Vec<(u64, Task)>> = Mutex::new(Vec::new());

pub(super) fn record(snapshot: &Snapshot) {
    let mut h = HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    for t in &snapshot.tasks {
        h.push((snapshot.seq, t.clone()));
    }
    let len = h.len();
    if len > 20_000 {
        h.drain(..len - 20_000);
    }
}

/// The published copies of one task, in order.
pub(crate) fn published(id: &str) -> Vec<(u64, Task)> {
    HISTORY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(_, t)| t.id == id)
        .cloned()
        .collect()
}

fn task(id: &str) -> Option<Task> {
    snapshot().tasks.into_iter().find(|t| t.id == id)
}

#[test]
fn progress_moves_forward_in_order_and_never_back() {
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let id = "test:order";
    start(id, Source::SimRun, "flight", "Flight 8.20 kg", None, None);
    let first = task(id).unwrap();
    assert_eq!(first.state, TaskState::Queued);
    assert_eq!(first.fraction, Some(0.0));
    progress(id, Step::stage("Flying the model", 0.1));
    progress(id, Step::parts("Landing dispersion", 10, 50, "flights"));
    let t = task(id).unwrap();
    assert_eq!(t.state, TaskState::Running);
    assert_eq!(t.stage, "Landing dispersion");
    assert_eq!(
        (t.done, t.total, t.unit.as_deref()),
        (Some(10), Some(50), Some("flights"))
    );
    assert!((t.fraction.unwrap() - 0.2).abs() < 1e-9);
    // A late, smaller report does not move the bar back.
    progress(id, Step::stage("Landing dispersion", 0.15));
    assert!((task(id).unwrap().fraction.unwrap() - 0.2).abs() < 1e-9);
    // Every published snapshot has a larger number than the one before.
    let seq = snapshot().seq;
    progress(id, Step::stage("Modelling the radio link", 0.6));
    assert!(snapshot().seq > seq);
    end(
        id,
        TaskState::Finished,
        None,
        Some(ResultRef {
            kind: "sim_run",
            id: "sim-1-00000000".into(),
        }),
    );
    let done = task(id).unwrap();
    assert_eq!(done.state, TaskState::Finished);
    assert_eq!(done.fraction, Some(1.0));
    assert!(done.ended_ms.is_some() && done.eta_s.is_none());
    assert_eq!(done.result.unwrap().id, "sim-1-00000000");
    // An ended task takes no more progress.
    progress(id, Step::stage("Saving", 0.9));
    assert_eq!(task(id).unwrap().stage, "Finished");
    // What the push carried, in order: queued, the stages, finished.
    let stages: Vec<String> = published(id).into_iter().map(|(_, t)| t.stage).collect();
    let mut order = stages.clone();
    order.dedup();
    assert_eq!(
        order,
        [
            "Queued",
            "Flying the model",
            "Landing dispersion",
            "Modelling the radio link",
            "Finished"
        ],
        "{stages:?}"
    );
    let seqs: Vec<u64> = published(id).into_iter().map(|(n, _)| n).collect();
    assert!(seqs.windows(2).all(|w| w[0] <= w[1]));
}

#[test]
fn a_reconnecting_reader_sees_the_run_mid_progress_in_the_snapshot() {
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let id = "test:reconnect";
    start(
        id,
        Source::Flightforge,
        "refine",
        "Refine",
        Some("operator".into()),
        None,
    );
    progress(id, Step::parts("Fitting", 4, 30, "steps"));
    // A reader that connects now (the connection's snapshot, the REST
    // route) gets the newest state at once, not a replay.
    let pushed = published(id).pop().unwrap().1;
    assert_eq!(pushed.stage, "Fitting");
    assert_eq!(pushed.done, Some(4));
    assert_eq!(task(id).unwrap(), pushed);
    let body = serde_json::to_value(snapshot()).unwrap();
    assert_eq!(body["format"], FORMAT);
    let row = body["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id)
        .unwrap()
        .clone();
    assert_eq!(row["source"], "flightforge");
    assert_eq!(row["state"], "running");
    assert_eq!(row["by"], "operator");
    end(
        id,
        TaskState::Interrupted,
        Some("FlightForge stopped.".into()),
        None,
    );
    assert_eq!(task(id).unwrap().state, TaskState::Interrupted);
}

#[test]
fn cancel_stops_only_what_the_station_can_stop() {
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let stopped = Arc::new(AtomicBool::new(false));
    let flag = stopped.clone();
    start(
        "test:cancel",
        Source::SimRun,
        "flight",
        "Run",
        None,
        Some(Box::new(move || {
            flag.store(true, Ordering::SeqCst);
            true
        })),
    );
    assert!(task("test:cancel").unwrap().cancellable);
    cancel("test:cancel").unwrap();
    assert!(stopped.load(Ordering::SeqCst), "the run was asked to stop");
    end(
        "test:cancel",
        TaskState::Cancelled,
        Some("Stopped before it finished.".into()),
        None,
    );
    let t = task("test:cancel").unwrap();
    assert!(!t.cancellable);
    assert_eq!(cancel("test:cancel").unwrap_err().0, StatusCode::CONFLICT);
    start(
        "test:nocancel",
        Source::Planner,
        "flight_setup",
        "Flight setup",
        None,
        None,
    );
    let (status, text) = cancel("test:nocancel").unwrap_err();
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(text.contains("cannot be stopped"), "{text}");
    assert_eq!(cancel("test:none").unwrap_err().0, StatusCode::NOT_FOUND);
    end("test:nocancel", TaskState::Finished, None, None);
}

#[test]
fn a_failure_is_stated_with_its_reason() {
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    start(
        "test:fail",
        Source::Flightforge,
        "refine",
        "Refine",
        None,
        None,
    );
    progress("test:fail", Step::stage("Flying", 0.3));
    end(
        "test:fail",
        TaskState::Failed,
        Some("The recording has no altitude column.".into()),
        None,
    );
    let t = task("test:fail").unwrap();
    assert_eq!(t.state, TaskState::Failed);
    assert_eq!(t.stage, "Failed");
    assert_eq!(
        t.error.as_deref(),
        Some("The recording has no altitude column.")
    );
    assert!(t.result.is_none());
    // The bar stays where it stopped: a failure is not shown as complete.
    assert!((t.fraction.unwrap() - 0.3).abs() < 1e-9);
}

#[test]
fn ended_tasks_are_kept_a_while_and_then_dropped() {
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for n in 0..(KEEP_ENDED + 3) {
        let id = format!("test:keep{n}");
        start(&id, Source::SimRun, "flight", "Run", None, None);
        end(&id, TaskState::Finished, None, None);
    }
    let ended = snapshot().tasks.iter().filter(|t| t.state.ended()).count();
    assert!(ended <= KEEP_ENDED, "{ended}");
    assert!(
        task(&format!("test:keep{}", KEEP_ENDED + 2)).is_some(),
        "the newest stays"
    );
    assert!(task("test:keep0").is_none(), "the oldest went");
    let mut reg = Registry::default();
    reg.tasks.push(Task {
        ended_ms: Some(0),
        state: TaskState::Finished,
        ..task(&format!("test:keep{}", KEEP_ENDED + 2)).unwrap()
    });
    prune(&mut reg, KEEP_ENDED_MS + 1);
    assert!(reg.tasks.is_empty(), "older than the keep time");
}

#[test]
fn the_time_left_is_estimated_only_from_enough_progress() {
    assert_eq!(eta(Some(0.0), 10_000), None);
    assert_eq!(eta(Some(0.02), 10_000), None, "too little done to say");
    assert_eq!(eta(Some(0.5), 500), None, "too early to say");
    assert_eq!(eta(Some(0.25), 10_000), Some(30.0));
    assert_eq!(eta(Some(1.0), 10_000), None);
    assert_eq!(eta(None, 10_000), None);
}

#[test]
fn list_changes_are_counted_and_pushed() {
    let before = snapshot();
    bump(List::Recordings);
    bump(List::Refined);
    let after = snapshot();
    assert!(after.seq > before.seq);
    let (before, after) = (before.revisions, after.revisions);
    assert!(after.recordings > before.recordings);
    assert!(after.refined > before.refined);
}

#[test]
fn the_dispersion_hook_belongs_to_one_thread_and_one_computation() {
    assert!(dispersion_hook().is_none());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let out = with_dispersion_hook(
        Arc::new(move |done, total| sink.lock().unwrap().push((done, total))),
        || {
            let hook = dispersion_hook().unwrap();
            hook(1, 2);
            std::thread::spawn(|| dispersion_hook().is_none())
                .join()
                .unwrap()
        },
    );
    assert!(out, "another thread has no hook of its own");
    assert!(dispersion_hook().is_none(), "removed afterwards");
    assert_eq!(*seen.lock().unwrap(), vec![(1, 2)]);
}
