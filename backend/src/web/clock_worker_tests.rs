use super::*;
use crate::telemetry_db::{LaunchClockKind, LaunchClockMsg};
use std::sync::{Condvar, Mutex, OnceLock};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    BeforeClaim,
    BeforeMutation,
    AfterMutation,
    Unpaused,
}
struct Pause {
    entered: tokio::sync::Notify,
    released: Mutex<bool>,
    changed: Condvar,
}
impl Pause {
    fn new() -> Self {
        Self {
            entered: tokio::sync::Notify::new(),
            released: Mutex::new(false),
            changed: Condvar::new(),
        }
    }
    fn block(&self) {
        self.entered.notify_one();
        let mut released = self.released.lock().unwrap();
        while !*released {
            released = self.changed.wait(released).unwrap();
        }
    }
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.changed.notify_all();
    }
    async fn entered(&self) {
        tokio::time::timeout(StdDuration::from_secs(3), self.entered.notified())
            .await
            .expect("actual worker must reach its pause");
    }
}
struct Probe {
    phase: Phase,
    pause: Pause,
    completed: tokio::sync::Notify,
}
type WorkerProbe = Mutex<Option<(usize, Arc<Probe>)>>;
type WriterPause = Mutex<Option<(PathBuf, Arc<Pause>)>>;
static WORKER: OnceLock<WorkerProbe> = OnceLock::new();
static WRITER: OnceLock<WriterPause> = OnceLock::new();
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
pub(crate) struct Completion(Arc<Probe>);
impl Drop for Completion {
    fn drop(&mut self) {
        self.0.completed.notify_one();
    }
}
fn probe(state: &AppState) -> Option<Arc<Probe>> {
    WORKER
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .as_ref()
        .filter(|(key, _)| *key == state as *const AppState as usize)
        .map(|(_, p)| p.clone())
}
pub(crate) fn completion(state: &AppState) -> Option<Completion> {
    probe(state).map(Completion)
}
pub(crate) fn pause_worker(state: &AppState, phase: Phase) {
    if let Some(p) = probe(state)
        && p.phase == phase
    {
        p.pause.block();
    }
}
pub(crate) fn pause_journal_before_save(path: &std::path::Path) {
    let p = WRITER
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .as_ref()
        .filter(|(key, _)| key == path)
        .map(|(_, p)| p.clone());
    if let Some(p) = p {
        p.block();
    }
}
struct WorkerGuard {
    key: usize,
    probe: Arc<Probe>,
}
impl WorkerGuard {
    fn install(state: &Arc<AppState>, phase: Phase) -> Self {
        let key = Arc::as_ptr(state) as usize;
        let probe = Arc::new(Probe {
            phase,
            pause: Pause::new(),
            completed: tokio::sync::Notify::new(),
        });
        *WORKER.get_or_init(Default::default).lock().unwrap() = Some((key, probe.clone()));
        Self { key, probe }
    }
    async fn completed(&self) {
        tokio::time::timeout(StdDuration::from_secs(3), self.probe.completed.notified())
            .await
            .expect("actual blocking closure must complete");
    }
}
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.probe.pause.release();
        let mut current = WORKER.get().unwrap().lock().unwrap();
        if current.as_ref().is_some_and(|(key, _)| *key == self.key) {
            *current = None;
        }
    }
}
pub(crate) struct WriterGuard {
    path: PathBuf,
    pause: Arc<Pause>,
}
impl WriterGuard {
    pub(crate) fn install(path: PathBuf) -> Self {
        let pause = Arc::new(Pause::new());
        *WRITER.get_or_init(Default::default).lock().unwrap() = Some((path.clone(), pause.clone()));
        Self { path, pause }
    }
}
impl WriterGuard {
    pub(crate) async fn entered(&self) {
        self.pause.entered().await;
    }
    pub(crate) fn release(&self) {
        self.pause.release();
    }
}
impl Drop for WriterGuard {
    fn drop(&mut self) {
        self.pause.release();
        let mut current = WRITER.get().unwrap().lock().unwrap();
        if current.as_ref().is_some_and(|(path, _)| *path == self.path) {
            *current = None;
        }
    }
}
async fn fixture() -> (
    crate::recording_export::tests::TestDirectory,
    Arc<AppState>,
    HeaderMap,
    PathBuf,
) {
    let (root, state, _rx, headers) = command_dispatch_tests::preauth_fixture().await;
    let path = root.0.join("actual-clock.json");
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    *state.launch_history.lock().unwrap() =
        crate::launch_history::Store::open(path.clone(), false, None, now, 0).unwrap();
    state.set_launch_clock(LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(now - 1_000),
        duration_ms: None,
    });
    flush(&state).await;
    (root, state, headers, path)
}
async fn flush(state: &AppState) {
    let waiter = state.launch_history.lock().unwrap().waiter();
    crate::launch_history::flush(waiter).await.unwrap();
}
fn http(state: Arc<AppState>, headers: HeaderMap) -> tokio::task::JoinHandle<(StatusCode, String)> {
    tokio::spawn(async move {
        send_command(State(state), headers, Json(TelemetryCommand::ResetTClock)).await
    })
}
async fn manual_stop(state: &Arc<AppState>, headers: HeaderMap) {
    let result = tokio::time::timeout(
        StdDuration::from_secs(3),
        send_command(State(state.clone()), headers, Json(TelemetryCommand::Abort)),
    )
    .await
    .unwrap();
    assert_eq!(result.0, StatusCode::ACCEPTED);
    assert!(state.manual_abort_intent.pending_epoch().is_some());
}
#[tokio::test]
async fn clock_worker_cancelled_http_keeps_actual_mutation_owned() {
    let _serial = SERIAL.lock().await;
    let (_root, state, headers, path) = fixture().await;
    let before = state.launch_history.lock().unwrap().snapshot();
    let disk_before = std::fs::read(&path).unwrap();
    let origin = crate::gse::automatic_generation(&state);
    let guard = WorkerGuard::install(&state, Phase::BeforeMutation);
    let request = http(state.clone(), headers.clone());
    guard.probe.pause.entered().await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    let inflight = state.operator_dispatch_inflight.load(Ordering::Acquire);
    let boundary = crate::gse::reset_generation::invalidate_capture_epoch(&state, origin);
    manual_stop(&state, headers).await;
    guard.probe.pause.release();
    guard.completed().await;
    flush(&state).await;
    let after = state.launch_history.lock().unwrap().snapshot();
    let disk_after = std::fs::read(&path).unwrap();
    eprintln!(
        "actual cancelled HTTP: inflight={inflight}, epoch_advanced={}, RAM_changed={}, journal_changed={}",
        boundary.is_ok(),
        after != before,
        disk_after != disk_before
    );
    assert_eq!(after.clock, LaunchClockMsg::idle());
    assert_ne!(
        disk_after, disk_before,
        "actual accepted worker must complete its journal write"
    );
    assert!(
        boundary.is_err(),
        "cancelled HTTP must not release the actual mutating worker's ownership"
    );
    assert_eq!(inflight, 1);
    assert!(crate::gse::reset_generation::invalidate_capture_epoch(&state, origin).is_ok());
}
#[tokio::test]
async fn clock_worker_cancelled_http_keeps_actual_journal_flush_owned() {
    let _serial = SERIAL.lock().await;
    let (_root, state, headers, path) = fixture().await;
    let origin = crate::gse::automatic_generation(&state);
    let worker = WorkerGuard::install(&state, Phase::AfterMutation);
    let writer = WriterGuard::install(path);
    let request = http(state.clone(), headers.clone());
    writer.pause.entered().await;
    // The nested state-clock lease must have returned before asserting the
    // outer worker's exact ownership during its separate durability wait.
    worker.probe.pause.entered().await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    let inflight = state.operator_dispatch_inflight.load(Ordering::Acquire);
    let boundary = crate::gse::reset_generation::invalidate_capture_epoch(&state, origin);
    manual_stop(&state, headers).await;
    worker.probe.pause.release();
    writer.pause.release();
    worker.completed().await;
    flush(&state).await;
    eprintln!(
        "actual cancelled HTTP journal flush: inflight={inflight}, epoch_advanced={}",
        boundary.is_ok()
    );
    assert!(
        boundary.is_err(),
        "journal ticket still writing must retain the worker claim through HTTP cancellation"
    );
    assert_eq!(inflight, 1);
    assert!(crate::gse::reset_generation::invalidate_capture_epoch(&state, origin).is_ok());
}
#[tokio::test]
async fn clock_worker_websocket_spawn_before_epoch_cannot_write_late() {
    let _serial = SERIAL.lock().await;
    let (_root, state, _headers, path) = fixture().await;
    let before = state.launch_history.lock().unwrap().snapshot();
    let disk_before = std::fs::read(&path).unwrap();
    let origin = crate::gse::automatic_generation(&state);
    let guard = WorkerGuard::install(&state, Phase::BeforeClaim);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/ws", get(ws_handler))
        .with_state(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/ws?token=preauth-test"))
            .await
            .unwrap();
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            r#"{"cmd":"ResetTClock"}"#.into(),
        ))
        .await
        .unwrap();
    guard.probe.pause.entered().await;
    assert!(crate::gse::reset_generation::invalidate_capture_epoch(&state, origin).is_ok());
    // Actual WS task has already spawned actual blocking work. Closing the
    // socket must not make that old origin acquire fresh authority later.
    socket.close(None).await.unwrap();
    guard.probe.pause.release();
    guard.completed().await;
    flush(&state).await;
    let after = state.launch_history.lock().unwrap().snapshot();
    let disk_after = std::fs::read(&path).unwrap();
    eprintln!(
        "actual detached WS: RAM_changed={}, journal_changed={}",
        after != before,
        disk_after != disk_before
    );
    server.abort();
    assert!(
        after == before && disk_after == disk_before,
        "spawned old-origin WS reset must not mutate RAM or journal after the epoch boundary"
    );
}
#[tokio::test]
async fn clock_worker_http_spawn_before_epoch_returns409_without_mutation() {
    let _serial = SERIAL.lock().await;
    let (_root, state, headers, path) = fixture().await;
    let before = state.launch_history.lock().unwrap().snapshot();
    let disk_before = std::fs::read(&path).unwrap();
    let origin = crate::gse::automatic_generation(&state);
    let worker = WorkerGuard::install(&state, Phase::BeforeClaim);
    let request = http(state.clone(), headers);
    worker.probe.pause.entered().await;
    assert!(crate::gse::reset_generation::invalidate_capture_epoch(&state, origin).is_ok());
    worker.probe.pause.release();
    worker.completed().await;
    assert_eq!(request.await.unwrap().0, StatusCode::CONFLICT);
    flush(&state).await;
    assert_eq!(state.launch_history.lock().unwrap().snapshot(), before);
    assert_eq!(std::fs::read(&path).unwrap(), disk_before);
}

#[tokio::test]
async fn clock_worker_current_http_and_websocket_remain_durable_and_authorized() {
    let _serial = SERIAL.lock().await;
    let (_root, state, headers, path) = fixture().await;
    let before = state.launch_history.lock().unwrap().snapshot();
    let disk_before = std::fs::read(&path).unwrap();
    assert_eq!(
        send_command(
            State(state.clone()),
            HeaderMap::new(),
            Json(TelemetryCommand::ResetTClock)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(state.launch_history.lock().unwrap().snapshot(), before);
    assert_eq!(std::fs::read(&path).unwrap(), disk_before);
    assert_eq!(
        http(state.clone(), headers).await.unwrap().0,
        StatusCode::OK
    );
    let clock = state.launch_history.lock().unwrap().snapshot();
    assert_eq!(clock.clock, LaunchClockMsg::idle());
    assert_eq!(clock.revision, before.revision + 1);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap()).unwrap()["current"],
        serde_json::to_value(&clock).unwrap()
    );
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);

    let (_root_ws, ws_state, _headers, ws_path) = fixture().await;
    let before = ws_state.launch_history.lock().unwrap().snapshot();
    let worker = WorkerGuard::install(&ws_state, Phase::Unpaused);
    let mut notices = ws_state.notifications_tx.subscribe();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/ws", get(ws_handler))
        .with_state(ws_state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/ws?token=preauth-test"))
            .await
            .unwrap();
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            r#"{"cmd":"ResetTClock"}"#.into(),
        ))
        .await
        .unwrap();
    worker.completed().await;
    let saved = tokio::time::timeout(StdDuration::from_secs(3), notices.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        saved
            .iter()
            .any(|n| n.message == "Primary T clock reset saved")
    );
    let clock = ws_state.launch_history.lock().unwrap().snapshot();
    assert_eq!(clock.clock, LaunchClockMsg::idle());
    assert_eq!(clock.revision, before.revision + 1);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(ws_path).unwrap()).unwrap()["current"],
        serde_json::to_value(&clock).unwrap()
    );
    assert_eq!(
        ws_state.operator_dispatch_inflight.load(Ordering::Acquire),
        0
    );
    socket.close(None).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn clock_worker_writer_timeout_is507_and_not_writer_quiescence() {
    let _serial = SERIAL.lock().await;
    let (_root, state, headers, path) = fixture().await;
    let disk_before = std::fs::read(&path).unwrap();
    let worker = WorkerGuard::install(&state, Phase::AfterMutation);
    let writer = WriterGuard::install(path.clone());
    let request = http(state.clone(), headers.clone());
    writer.pause.entered().await;
    // The nested state-clock lease must have returned before asserting the
    // outer worker's exact ownership during its separate durability wait.
    worker.probe.pause.entered().await;
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 1);
    manual_stop(&state, headers).await;
    worker.probe.pause.release();
    // Exercise the production ten-second wait deadline unchanged. The
    // separate journal thread stays paused after this HTTP failure.
    let response = tokio::time::timeout(StdDuration::from_secs(15), request)
        .await
        .unwrap()
        .unwrap();
    worker.completed().await;
    assert_eq!(
        response,
        (
            StatusCode::INSUFFICIENT_STORAGE,
            "T clock reset was not saved".to_string()
        )
    );
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
    assert!(
        !*writer.pause.released.lock().unwrap(),
        "the actual writer is still blocked after timeout"
    );
    assert_eq!(std::fs::read(&path).unwrap(), disk_before);
    assert_eq!(
        state.launch_history.lock().unwrap().snapshot().clock,
        LaunchClockMsg::idle()
    );
    eprintln!(
        "actual timeout: HTTP507, claim_released=true, actual_writer_still_paused=true, journal_unchanged=true; NOT quiescent"
    );
    // No epoch advance is attempted: the full coordinator must inspect
    // its journal prefix rather than use a timeout/zero owner count as proof.
    writer.pause.release();
    flush(&state).await;
    assert_ne!(std::fs::read(path).unwrap(), disk_before);
}

#[tokio::test]
async fn recovery_admission_journal_blocks_epoch_until_actual_prefix_and_preserves_manual_stop() {
    use crate::gse::reset_generation::{
        advance_with_clock_fence, close_operator_admission, reopen_operator_admission_and_journal,
    };
    let _serial = SERIAL.lock().await;
    let (_root, state, headers, _path) = fixture().await;
    let generation = crate::gse::automatic_generation(&state);
    let inflight = crate::gse::claim_operator_dispatch(&state, generation).unwrap();
    close_operator_admission(&state, generation, 71).unwrap();
    assert!(close_operator_admission(&state, generation, 72).is_err());
    close_operator_admission(&state, generation, 71).unwrap();
    assert!(crate::gse::claim_operator_dispatch(&state, generation).is_none());
    assert_eq!(
        crate::gse::record_operator_command(
            &state,
            generation,
            &TelemetryCommand::Postinit,
            10_000,
            500
        ),
        crate::gse::OperatorCommandAdmission::Stale
    );
    assert!(
        crate::telemetry_task::command_at_dispatch(&state, TelemetryCommand::Nitrogen).is_none()
    );
    assert!(matches!(
        crate::telemetry_task::command_at_dispatch(&state, TelemetryCommand::Abort),
        Some(TelemetryCommand::Abort)
    ));
    // The real authenticated HTTP clock mutation is also refused while closed.
    let rejected = http(state.clone(), headers.clone()).await.unwrap();
    manual_stop(&state, headers).await;
    assert_eq!(rejected.0, StatusCode::CONFLICT);
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    let fence = state
        .launch_history
        .lock()
        .unwrap()
        .close_for_recovery(71)
        .unwrap();
    assert!(
        advance_with_clock_fence(&state, generation, 71, &fence).is_err(),
        "old unstaged prefix cannot publish"
    );
    let writer = WriterGuard::install(_path.clone());
    let staged = state
        .launch_history
        .lock()
        .unwrap()
        .stage_recovery_revision(&fence)
        .unwrap();
    writer.pause.entered().await;
    assert!(
        advance_with_clock_fence(&state, generation, 71, &staged).is_err(),
        "pending real writer cannot publish"
    );
    assert!(reopen_operator_admission_and_journal(&state, generation, 71, &staged).is_err());
    writer.pause.release();
    flush(&state).await;
    assert!(
        advance_with_clock_fence(&state, generation, 71, &staged).is_err(),
        "inflight owner still blocks publication"
    );
    drop(inflight);
    assert!(advance_with_clock_fence(&state, generation, 72, &staged).is_err());
    assert_eq!(
        advance_with_clock_fence(&state, generation, 71, &staged).unwrap(),
        generation + 1
    );
    assert!(crate::gse::claim_operator_dispatch(&state, generation + 1).is_none());
    assert!(crate::gse::capture_operator_origin(&state).is_none());
    assert!(advance_with_clock_fence(&state, generation, 71, &staged).is_err());
    assert!(reopen_operator_admission_and_journal(&state, generation, 72, &staged).is_err());
    reopen_operator_admission_and_journal(&state, generation, 71, &staged).unwrap();
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .automatic_actions_inhibited()
    );
    assert!(crate::gse::claim_operator_dispatch(&state, generation).is_none());
    assert!(crate::gse::claim_operator_dispatch(&state, generation + 1).is_some());
    assert_eq!(
        crate::gse::record_operator_command(
            &state,
            generation,
            &TelemetryCommand::Postinit,
            10_001,
            500
        ),
        crate::gse::OperatorCommandAdmission::Stale
    );
    assert_eq!(
        crate::gse::record_operator_command(
            &state,
            generation + 1,
            &TelemetryCommand::Postinit,
            10_002,
            500
        ),
        crate::gse::OperatorCommandAdmission::Fresh
    );
    assert!(reopen_operator_admission_and_journal(&state, generation, 71, &staged).is_err());
}

#[tokio::test]
async fn recovery_owner_transfer_preserves_pending_writer_and_revokes_every_old_ticket() {
    use crate::gse::reset_generation::{
        advance_with_clock_fence, close_operator_admission, reopen_operator_admission_and_journal,
        transfer_closed_recovery_owner,
    };
    let _serial = SERIAL.lock().await;
    let (_root, state, headers, path) = fixture().await;
    let generation = crate::gse::automatic_generation(&state);
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    let before = state.launch_history.lock().unwrap().snapshot();
    let inflight = crate::gse::claim_operator_dispatch(&state, generation).unwrap();
    close_operator_admission(&state, generation, 501).unwrap();
    let first = state
        .launch_history
        .lock()
        .unwrap()
        .close_for_recovery(501)
        .unwrap();
    let writer = WriterGuard::install(path.clone());
    let staged = state
        .launch_history
        .lock()
        .unwrap()
        .stage_recovery_revision(&first)
        .unwrap();
    writer.pause.entered().await;
    let disk = std::fs::read(&path).unwrap();
    assert!(transfer_closed_recovery_owner(&state, generation, 501, 502, &staged).is_err());
    drop(inflight);
    for (expected, old, new) in [
        (generation + 1, 501, 502),
        (generation, 500, 502),
        (generation, 501, 0),
        (generation, 501, u64::MAX),
        (generation, 501, 501),
    ] {
        assert!(transfer_closed_recovery_owner(&state, expected, old, new, &staged).is_err());
    }
    let transferred =
        transfer_closed_recovery_owner(&state, generation, 501, 502, &staged).unwrap();
    assert!(crate::gse::capture_operator_origin(&state).is_none());
    assert!(http(state.clone(), headers.clone()).await.unwrap().0 == StatusCode::CONFLICT);
    assert_eq!(std::fs::read(&path).unwrap(), disk);
    assert!(
        !state
            .launch_history
            .lock()
            .unwrap()
            .recovery_quiescent(&transferred)
            .unwrap()
    );
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .recovery_quiescent(&staged)
            .is_err()
    );
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .retry_recovery_save(&staged)
            .is_err()
    );
    assert!(transfer_closed_recovery_owner(&state, generation, 501, 503, &staged).is_err());
    assert!(advance_with_clock_fence(&state, generation, 502, &transferred).is_err());
    assert!(reopen_operator_admission_and_journal(&state, generation, 501, &staged).is_err());
    writer.pause.release();
    flush(&state).await;
    assert_eq!(
        advance_with_clock_fence(&state, generation, 502, &transferred).unwrap(),
        generation + 1
    );
    // A later terminated supervisor may have already advanced the host
    // generation. Its replacement must use the current generation and
    // retain the same staged clock instead of incrementing it twice.
    let newest =
        transfer_closed_recovery_owner(&state, generation + 1, 502, 503, &transferred).unwrap();
    assert!(reopen_operator_admission_and_journal(&state, generation, 502, &transferred).is_err());
    reopen_operator_admission_and_journal(&state, generation, 503, &newest).unwrap();
    let after = state.launch_history.lock().unwrap().snapshot();
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(after.clock, before.clock);
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .automatic_actions_inhibited()
    );
    assert!(crate::gse::claim_operator_dispatch(&state, generation).is_none());
    assert!(crate::gse::claim_operator_dispatch(&state, generation + 1).is_some());
    assert!(transfer_closed_recovery_owner(&state, generation + 1, 503, 504, &newest).is_err());
}

#[tokio::test]
async fn recovery_owner_transfer_keeps_terminal_io_failure_closed_until_explicit_retry() {
    use crate::gse::reset_generation::{
        advance_with_clock_fence, close_operator_admission, reopen_operator_admission_and_journal,
        transfer_closed_recovery_owner,
    };
    let _serial = SERIAL.lock().await;
    let (_root, state, _headers, path) = fixture().await;
    let generation = crate::gse::automatic_generation(&state);
    close_operator_admission(&state, generation, 601).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("sentinel"), b"preserve").unwrap();
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .inhibit_automatic_actions()
            .is_err()
    );
    let first = state
        .launch_history
        .lock()
        .unwrap()
        .close_for_recovery(601)
        .unwrap();
    let transferred = transfer_closed_recovery_owner(&state, generation, 601, 602, &first).unwrap();
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .recovery_quiescent(&transferred)
            .is_err()
    );
    assert!(advance_with_clock_fence(&state, generation, 602, &transferred).is_err());
    assert!(reopen_operator_admission_and_journal(&state, generation, 602, &transferred).is_err());
    assert_eq!(std::fs::read(path.join("sentinel")).unwrap(), b"preserve");
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .retry_recovery_save(&first)
            .is_err()
    );
    // External fixture repair is deliberate; the implementation never
    // removes/rewrites an unreadable target just to make recovery succeed.
    std::fs::remove_dir_all(&path).unwrap();
    let retried = state
        .launch_history
        .lock()
        .unwrap()
        .retry_recovery_save(&transferred)
        .unwrap();
    flush(&state).await;
    let staged = state
        .launch_history
        .lock()
        .unwrap()
        .stage_recovery_revision(&retried)
        .unwrap();
    flush(&state).await;
    advance_with_clock_fence(&state, generation, 602, &staged).unwrap();
    // Shutdown always defeats the supervisor, including a replacement.
    state.launch_history.lock().unwrap().close_and_waiter();
    assert!(transfer_closed_recovery_owner(&state, generation + 1, 602, 603, &staged).is_err());
    assert!(reopen_operator_admission_and_journal(&state, generation, 602, &staged).is_err());
    assert!(crate::gse::capture_operator_origin(&state).is_none());
}

#[tokio::test]
async fn recovery_remote_clock_keeps_receive_origin_and_actual_worker_lease_through_save() {
    use crate::gse::reset_generation::{
        advance_with_clock_fence, close_operator_admission, reopen_operator_admission_and_journal,
    };
    let _serial = SERIAL.lock().await;
    let (_root, state, _headers, path) = fixture().await;
    let original = crate::gse::capture_operator_origin(&state).unwrap();
    close_operator_admission(&state, original, 91).unwrap();
    let closed_origin = crate::gse::capture_operator_origin(&state);
    assert!(closed_origin.is_none());
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    let fence = state
        .launch_history
        .lock()
        .unwrap()
        .close_for_recovery(91)
        .unwrap();
    let staged = state
        .launch_history
        .lock()
        .unwrap()
        .stage_recovery_revision(&fence)
        .unwrap();
    flush(&state).await;
    advance_with_clock_fence(&state, original, 91, &staged).unwrap();
    reopen_operator_admission_and_journal(&state, original, 91, &staged).unwrap();
    let expected = state.launch_history.lock().unwrap().snapshot();
    let disk = std::fs::read(&path).unwrap();
    // Even a request carrying the newly visible record cannot become a
    // new request if it was received while admission was closed.
    for rejected_origin in [closed_origin, Some(original)] {
        assert!(
            crate::launch_clock_sync::reset_primary_for_origin(&state, rejected_origin, &expected)
                .is_err()
        );
        assert_eq!(state.launch_history.lock().unwrap().snapshot(), expected);
        assert_eq!(std::fs::read(&path).unwrap(), disk);
    }
    let fresh = crate::gse::capture_operator_origin(&state);
    let worker = WorkerGuard::install(&state, Phase::AfterMutation);
    let writer = WriterGuard::install(path.clone());
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let work = state.clone();
    let actual = tokio::task::spawn_blocking(move || {
        let result = crate::launch_clock_sync::reset_primary_for_origin(&work, fresh, &expected);
        let _ = done_tx.send(result);
    });
    writer.pause.entered().await;
    // The nested state-clock lease must have returned before asserting the
    // outer worker's exact ownership during its separate durability wait.
    worker.probe.pause.entered().await;
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 1);
    actual.abort();
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 1);
    let current_generation = crate::gse::automatic_generation(&state);
    assert!(
        crate::gse::reset_generation::invalidate_capture_epoch(&state, current_generation).is_err()
    );
    assert_eq!(crate::gse::automatic_generation(&state), current_generation);
    assert_eq!(std::fs::read(&path).unwrap(), disk);
    worker.probe.pause.release();
    writer.pause.release();
    tokio::time::timeout(StdDuration::from_secs(3), done_rx)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
    assert_ne!(std::fs::read(&path).unwrap(), disk);
}

#[tokio::test]
async fn recovery_journal_timeout_never_proves_quiescence_and_closed_store_blocks_late_reset() {
    let _serial = SERIAL.lock().await;
    let (_root, state, headers, path) = fixture().await;
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    let worker = WorkerGuard::install(&state, Phase::Unpaused);
    let writer = WriterGuard::install(path.clone());
    let request = http(state.clone(), headers.clone());
    writer.pause.entered().await;
    let response = tokio::time::timeout(StdDuration::from_secs(15), request)
        .await
        .unwrap()
        .unwrap();
    worker.completed().await;
    assert_eq!(response.0, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
    let disk = std::fs::read(&path).unwrap();
    let fence = state
        .launch_history
        .lock()
        .unwrap()
        .close_for_recovery(7)
        .unwrap();
    assert!(
        !state
            .launch_history
            .lock()
            .unwrap()
            .recovery_quiescent(&fence)
            .unwrap()
    );
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .reopen_after_recovery(&fence)
            .is_err()
    );
    let clock = state.launch_history.lock().unwrap().snapshot();
    let late = tokio::time::timeout(StdDuration::from_secs(3), http(state.clone(), headers))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(late.0, StatusCode::CONFLICT);
    assert_eq!(state.launch_history.lock().unwrap().snapshot(), clock);
    assert_eq!(std::fs::read(&path).unwrap(), disk);
    writer.pause.release();
    flush(&state).await;
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .recovery_quiescent(&fence)
            .unwrap()
    );
    assert_ne!(std::fs::read(&path).unwrap(), disk);
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .reopen_after_recovery(&fence)
            .is_err()
    );
    let staged = state
        .launch_history
        .lock()
        .unwrap()
        .stage_recovery_revision(&fence)
        .unwrap();
    flush(&state).await;
    state
        .launch_history
        .lock()
        .unwrap()
        .reopen_after_recovery(&staged)
        .unwrap();
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .automatic_actions_inhibited()
    );
    eprintln!(
        "actual timed-out worker: claim0 whilewriterpaused => fencePending; actual lateHTTP409 noRAM/noJournal; release+realflush => exactprefixDurable; inhibitionretained"
    );
}

#[tokio::test]
async fn recovery_journal_wrong_owner_and_shutdown_cannot_reopen_a_recovery_fence() {
    let _serial = SERIAL.lock().await;
    let (_root, state, _headers, _path) = fixture().await;
    let mut history = state.launch_history.lock().unwrap();
    assert!(
        history.close_for_recovery(7).is_err(),
        "inhibition is a required precondition"
    );
    history.inhibit_automatic_actions().unwrap();
    let fence = history.close_for_recovery(7).unwrap();
    assert!(history.recovery_quiescent(&fence).unwrap());
    assert!(history.close_for_recovery(8).is_err());
    assert!(history.reset_primary(123456, 0).is_err());
    history.close_and_waiter();
    assert!(history.recovery_quiescent(&fence).is_err());
    assert!(history.reopen_after_recovery(&fence).is_err());
    assert!(history.automatic_actions_inhibited());
}

#[tokio::test]
async fn recovery_journal_failed_atomic_write_remains_closed_and_never_formats_the_path() {
    let _serial = SERIAL.lock().await;
    let (root, state, _headers, path) = fixture().await;
    // Occupy the exact target with a directory in this disposable
    // fixture; the actual writer must fail rather than reformat it.
    let saved = std::fs::read(&path).unwrap();
    let sibling = root.0.join("saved-before-write-failure");
    std::fs::write(&sibling, &saved).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("sentinel"), b"keep this directory").unwrap();
    let fence = {
        let mut history = state.launch_history.lock().unwrap();
        assert!(history.inhibit_automatic_actions().is_err());
        let fence = history.close_for_recovery(7).unwrap();
        assert!(history.recovery_quiescent(&fence).is_err());
        assert!(history.reopen_after_recovery(&fence).is_err());
        assert!(history.reset_primary(123456, 0).is_err());
        assert!(path.is_dir());
        assert_eq!(
            std::fs::read(path.join("sentinel")).unwrap(),
            b"keep this directory"
        );
        assert_eq!(std::fs::read(sibling).unwrap(), saved);
        fence
    };
    // Only this explicit repair+retry of the known snapshot resumes IO.
    std::fs::remove_dir_all(&path).unwrap();
    let retried = state
        .launch_history
        .lock()
        .unwrap()
        .retry_recovery_save(&fence)
        .unwrap();
    flush(&state).await;
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .recovery_quiescent(&retried)
            .unwrap()
    );
    let staged = state
        .launch_history
        .lock()
        .unwrap()
        .stage_recovery_revision(&retried)
        .unwrap();
    flush(&state).await;
    state
        .launch_history
        .lock()
        .unwrap()
        .reopen_after_recovery(&staged)
        .unwrap();
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .automatic_actions_inhibited()
    );
}

#[tokio::test]
async fn recovery_journal_revision_preserves_time_but_rejects_preboundary_remote_reset_contract() {
    let _serial = SERIAL.lock().await;
    let (_root, state, _headers, path) = fixture().await;
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    let original = state.launch_history.lock().unwrap().snapshot();
    let fence = state
        .launch_history
        .lock()
        .unwrap()
        .close_for_recovery(7)
        .unwrap();
    let staged = state
        .launch_history
        .lock()
        .unwrap()
        .stage_recovery_revision(&fence)
        .unwrap();
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .recovery_quiescent(&fence)
            .is_err()
    );
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .stage_recovery_revision(&staged)
            .is_err()
    );
    flush(&state).await;
    state
        .launch_history
        .lock()
        .unwrap()
        .reopen_after_recovery(&staged)
        .unwrap();
    let current = state.launch_history.lock().unwrap().snapshot();
    assert_eq!(current.clock, original.clock);
    assert_eq!(current.t0_utc_ms, original.t0_utc_ms);
    assert_eq!(current.session, original.session);
    assert_eq!(current.authority, original.authority);
    assert_eq!(current.revision, original.revision + 1);
    let disk = std::fs::read(&path).unwrap();
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .reset_expected_primary(&original, 123456, 0)
            .is_err()
    );
    assert_eq!(state.launch_history.lock().unwrap().snapshot(), current);
    assert_eq!(std::fs::read(&path).unwrap(), disk);
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .automatic_actions_inhibited()
    );
}
