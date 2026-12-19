//! Beginning and ending captures, pending state and materializing saved captures.

use super::*;

pub(super) fn station_mode_id() -> String {
    crate::station_mode_switch::mode_id(crate::runtime_mode::current()).to_owned()
}
pub(super) fn now_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}
pub(super) fn publish(state: &AppState) {
    state.update_recording_captures(state.recording_store.briefs());
}
// ---------------------------------------------------------------------------
// Trigger hooks (RAM only; safe from any thread, no await, no file IO)
// ---------------------------------------------------------------------------

pub(crate) fn begin(state: &AppState, mut request: BeginRequest<'_>) {
    let kind = request.kind;
    // The motor setup a burn report of this capture is compared with (RAM only:
    // the last provider check and the saved choices; docs/motor-provider.md).
    if let Some(details) = request.details.as_object_mut() {
        details.insert("motor_setup".into(), crate::motor_provider::capture_stamp());
    }
    if state
        .recording_store
        .begin(request, now_ms(), &station_mode_id())
    {
        log::info!("event capture started: {}", kind.id());
        publish(state);
    }
}
pub(crate) fn end(state: &AppState, kind: EventKind, key: &str, result: &str) {
    if state.recording_store.end(kind, key, now_ms(), result) {
        log::info!("event capture ending ({}): {result}", kind.id());
        publish(state);
    }
}
/// A level trigger: capture while `active`.
pub(crate) fn level(
    state: &AppState,
    kind: EventKind,
    key: &str,
    active: bool,
    label: &str,
    result: &str,
) {
    if !state.recording_store.rolling_enabled() {
        return;
    }
    let open = state.recording_store.is_open(kind, key);
    if active && !open {
        begin(
            state,
            BeginRequest {
                kind,
                key,
                label,
                operator: None,
                details: serde_json::Value::Null,
            },
        );
    } else if !active && open {
        end(state, kind, key, result);
    }
}
pub(super) const FLIGHT_KEY: &str = "flight";
// ---------------------------------------------------------------------------
// Capture task: persistence and materialization
// ---------------------------------------------------------------------------

pub(super) fn pending_path(root: &Path) -> PathBuf {
    events_dir(root).join(PENDING_FILE)
}
pub(crate) fn load_pending(root: &Path) -> Vec<Capture> {
    std::fs::read(pending_path(root))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}
/// Persist pending captures if they changed (cheap; once per tick).
pub(crate) fn persist_pending(state: &AppState, root: &Path) {
    if let Some(captures) = state.recording_store.take_dirty() {
        let bytes = serde_json::to_vec_pretty(&captures).unwrap_or_default();
        if let Err(error) = write_atomic(&pending_path(root), &bytes) {
            log::warn!("could not persist pending event captures: {error}");
        }
    }
}
/// Copies due captures out of the ring. Runs beside the DB actor until shutdown.
pub(crate) async fn capture_task(
    state: std::sync::Arc<AppState>,
    root: PathBuf,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut ticks = 0u64;
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = shutdown.recv() => {
                persist_pending(&state, &root);
                return;
            }
        }
        // A launch capture the countdown opened has no flight state to end it.
        resume_launch_clock_capture(&state);
        run_due(&state, &root).await;
        persist_pending(&state, &root);
        if crate::sd_download::take_launch_fetch() {
            tokio::spawn(crate::sd_download::fetch_launch_files(state.clone()));
        }
        // Burn reports: the live provisional one and queued capture recomputes.
        crate::burn_report::tick(&state, &root);
        // FC SD collection after landing (trigger, and the worker after a restart).
        crate::sd_download::fc::tick(&state, &root);
        // Pending DAQ lead-up fetches (also after a restart) run in the background.
        ticks = ticks.wrapping_add(1);
        if ticks % 15 == 0 {
            // Uploaded board files waiting for a capture that closed.
            let root_owned = root.clone();
            let open = crate::board_upload::open_captures(&state);
            tokio::task::spawn_blocking(move || {
                crate::board_upload::process_waiting(&root_owned, &open)
            });
        }
        if ticks % 15 == 0 && crate::sd_download::leadup::pending(&root) {
            tokio::spawn(crate::sd_download::leadup::run(state.clone()));
        }
    }
}
pub(crate) async fn run_due(state: &AppState, root: &Path) -> Vec<Result<CaptureSaved, String>> {
    let due = state.recording_store.due(now_ms());
    let mut results = Vec::new();
    for capture in due {
        let result = materialize(root, &capture, now_ms())
            .await
            .map_err(|e| e.to_string());
        match &result {
            Ok(saved) => {
                // Test fire and the integrated ground test also get the GSE
                // CSV beside each capture (rolling segments do not).
                if crate::runtime_mode::is_test_fire_or_igt() {
                    let db = saved
                        .folder
                        .join(CAPTURE_FILE)
                        .to_string_lossy()
                        .into_owned();
                    let csv = crate::test_fire_csv::csv_path_for_db_path(&db);
                    let calibration = state.loadcell_calibration.lock().unwrap().clone();
                    if let Err(error) =
                        crate::test_fire_csv::export_recording_csv(&db, &csv, &calibration).await
                    {
                        log::error!("test-fire CSV for capture {} failed: {error}", saved.id);
                    }
                }
                state.recording_store.finish(capture.serial);
                // A new recording: the Simulator's Compare and Refine lists re-read.
                crate::sim_progress::bump(crate::sim_progress::List::Recordings);
                if matches!(
                    capture.kind,
                    EventKind::Launch | EventKind::Hitl | EventKind::GroundTest
                ) {
                    // Board SD launch files follow the launch capture: attach any
                    // already downloaded, then fetch the DAQ's over the network.
                    // Uploaded files waiting for this capture to close follow.
                    let root_owned = root.to_path_buf();
                    let open = crate::board_upload::open_captures(state);
                    let _ = tokio::task::spawn_blocking(move || {
                        board_sd::rescan_downloads(&root_owned);
                        crate::board_upload::process_waiting(&root_owned, &open);
                    })
                    .await;
                    // In every mode (HITL, integrated ground test and test fire
                    // too): the burn report's final version needs the DAQ file.
                    crate::sd_download::schedule_launch_fetch();
                    crate::burn_report::capture_saved(&capture, &saved.folder);
                    if capture.kind != EventKind::GroundTest {
                        crate::recording_preview::flight_saved(root);
                    }
                }
                if capture.kind == EventKind::FillDumpTest {
                    // The DAQ part is cut from the DAQ's ordinary session file
                    // (no launch file exists) once SD downloads are allowed.
                    // HTFP and other uploads match the capture window.
                    let root_owned = root.to_path_buf();
                    let folder = saved.folder.clone();
                    let open = crate::board_upload::open_captures(state);
                    let started = capture.details["fill_dump_test_id"]
                        .as_str()
                        .and_then(|id| id.strip_prefix("fill_dump_"))
                        .and_then(|ms| ms.parse::<i64>().ok())
                        .unwrap_or(capture.event_start_ms);
                    let (from, to) = (
                        capture.window_start_ms,
                        capture.ready_at().unwrap_or(capture.max_end_ms),
                    );
                    let _ = tokio::task::spawn_blocking(move || {
                        crate::board_upload::process_waiting(&root_owned, &open);
                        crate::sd_download::leadup::enqueue_window(
                            &root_owned,
                            "DAQ",
                            &folder,
                            &crate::gse::fill_dump::daq_file_name(started),
                            from,
                            to,
                        );
                    })
                    .await;
                }
                let message = format!(
                    "Saved {} capture \"{}\" ({} telemetry rows) to {}",
                    capture.kind.title(),
                    capture.label,
                    saved.telemetry_rows,
                    saved.folder.display()
                );
                log::info!("{message}");
                state.add_temporary_notification(message);
            }
            Err(error) => {
                log::error!("event capture {} failed: {error}", capture.kind.id());
                crate::web::emit_warning(
                    state,
                    format!(
                        "Could not save the {} capture yet (will retry): {error}",
                        capture.kind.title()
                    ),
                );
                state.recording_store.retry(capture.serial);
            }
        }
        publish(state);
        results.push(result);
    }
    results
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Manifest {
    pub format: String,
    pub version: u32,
    pub id: String,
    pub event_type: EventKind,
    pub title: String,
    pub label: String,
    pub event_start_ms: i64,
    pub event_end_ms: i64,
    pub window_start_ms: i64,
    pub window_end_ms: i64,
    pub pre_roll_s: i64,
    pub post_roll_s: i64,
    pub station_mode: String,
    /// Where the data came from: "hardware", "firmware_sim" (simulated board firmware) or "internal_flight_sim".
    #[serde(default)]
    pub provenance: Option<String>,
    #[serde(default)]
    pub simulated: bool,
    pub versions: serde_json::Value,
    pub operator: Option<String>,
    pub result: Option<String>,
    pub rows: BTreeMap<String, i64>,
    pub data_from_ms: Option<i64>,
    pub data_to_ms: Option<i64>,
    pub pre_roll_truncated: bool,
    pub source_segments: Vec<String>,
    pub saved_at_ms: i64,
    #[serde(default)]
    pub details: serde_json::Value,
    /// Board SD launch files attached automatically (`board_sd/<BOARD>/`).
    #[serde(default)]
    pub board_sd: Vec<board_sd::BoardSdEntry>,
}
pub struct CaptureSaved {
    pub folder: PathBuf,
    pub id: String,
    pub telemetry_rows: i64,
}
pub(crate) fn unique_folder(dir: &Path, base: &str) -> (String, PathBuf) {
    let mut name = base.to_owned();
    let mut n = 2;
    loop {
        let path = dir.join(&name);
        if !path.exists() {
            return (name, path);
        }
        name = format!("{base}_{n}");
        n += 1;
    }
}
pub(super) const CONTEXT_TYPES: [&str; 2] = ["GS_STATION_MODE", "GS_IGT"];
pub(super) type TelemetryRow = (
    i64,
    Option<i64>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);
pub(super) async fn table_exists(db: &sqlx::SqlitePool, schema: &str, name: &str) -> bool {
    let sql = format!("SELECT COUNT(*) FROM {schema}.sqlite_master WHERE type='table' AND name=?");
    sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
        .bind(name)
        .fetch_one(db)
        .await
        .unwrap_or(0)
        > 0
}
