//! The report store: the live provisional reports, the queued folder
//! recomputes, and the reports saved beside each capture.
use super::*;

#[derive(Default)]
pub(super) struct Runtime {
    /// Live provisional reports by capture serial.
    live: BTreeMap<u64, BurnReport>,
    /// Live captures whose burn gave no report, by serial.
    live_missing: BTreeMap<u64, missing::Missing>,
    /// Capture serials already looked at live.
    seen: HashSet<u64>,
    /// Capture serials saved: a live report computed after the save is dropped.
    saved: HashSet<u64>,
    /// Capture folders waiting for a (re)compute.
    pub(super) queue: Vec<PathBuf>,
    scanned: bool,
    running: HashSet<PathBuf>,
}

pub(super) static RUNTIME: LazyLock<Mutex<Runtime>> = LazyLock::new(Default::default);

/// A DAQ SD launch file was attached to this capture folder, or the capture
/// was saved: recompute its report at the next tick. RAM only.
pub(crate) fn request_recompute(folder: &Path) {
    let mut rt = RUNTIME.lock().unwrap();
    if !rt.queue.iter().any(|f| f == folder) {
        rt.queue.push(folder.to_path_buf());
    }
}

/// Whether a report recompute of this capture folder runs now (a capture
/// is not deleted while its report is being written).
pub(crate) fn recompute_running(folder: &Path) -> bool {
    RUNTIME.lock().unwrap().running.contains(folder)
}

/// Holds capture folders against a report recompute while they are deleted:
/// the recompute tick skips a folder marked running. Released on drop.
pub(crate) struct FolderHold(Vec<PathBuf>);

impl Drop for FolderHold {
    fn drop(&mut self) {
        let mut rt = RUNTIME.lock().unwrap();
        for f in &self.0 {
            rt.running.remove(f);
        }
    }
}

/// Marks `folders` busy for a delete. None while a recompute of any of them runs.
pub(crate) fn hold_folders(folders: &[PathBuf]) -> Option<FolderHold> {
    let mut rt = RUNTIME.lock().unwrap();
    if folders.iter().any(|f| rt.running.contains(f)) {
        return None;
    }
    let mut held = Vec::new();
    for f in folders {
        if rt.running.insert(f.clone()) {
            held.push(f.clone());
        }
    }
    Some(FolderHold(held))
}

/// A deleted capture folder leaves the recompute queue.
pub(crate) fn forget_folder(folder: &Path) {
    RUNTIME.lock().unwrap().queue.retain(|f| f != folder);
}

/// The capture task saved a launch/HITL capture.
pub(crate) fn capture_saved(capture: &crate::recording_store::Capture, folder: &Path) {
    if !matches!(capture.kind, EventKind::Launch | EventKind::Hitl) {
        return;
    }
    {
        let mut rt = RUNTIME.lock().unwrap();
        rt.live.remove(&capture.serial);
        rt.live_missing.remove(&capture.serial);
        rt.saved.insert(capture.serial);
    }
    request_recompute(folder);
}

fn flight_folders(root: &Path) -> Vec<PathBuf> {
    [EventKind::Launch, EventKind::Hitl]
        .into_iter()
        .flat_map(|kind| {
            std::fs::read_dir(crate::recording_store::events_dir(root).join(kind.id()))
                .into_iter()
                .flatten()
                .flatten()
        })
        .map(|e| e.path())
        .filter(|p| p.join(MANIFEST_FILE).exists())
        .collect()
}

/// Once per second from the capture task: the live provisional report and
/// the queued folder recomputes. Both run off the capture task (a report may
/// run FlightForge for up to its timeout), so they never hold up its
/// `run_due` and `persist_pending`.
pub(crate) fn tick(state: &Arc<AppState>, root: &Path) {
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    live_tick(state, now, compute);
    let folders = {
        let mut rt = RUNTIME.lock().unwrap();
        if !rt.scanned {
            rt.scanned = true;
            // After a restart: captures with a DAQ file but no final report.
            for folder in flight_folders(root) {
                let has_daq = crate::recording_store::read_manifest(&folder).is_some_and(|m| {
                    m.board_sd.iter().any(|e| {
                        e.board == "DAQ"
                            || crate::recording_store::board_sd::EXTERNAL_BOARDS
                                .contains(&e.board.as_str())
                    })
                });
                let final_saved = read_report(&folder).is_some_and(|r| r.status == Status::Final);
                if has_daq && !final_saved && !rt.queue.contains(&folder) {
                    rt.queue.push(folder);
                }
            }
        }
        let queue = std::mem::take(&mut rt.queue);
        let mut start = Vec::new();
        for folder in queue {
            if rt.running.insert(folder.clone()) {
                start.push(folder);
            } else {
                rt.queue.push(folder);
            }
        }
        start
    };
    for folder in folders {
        let state = state.clone();
        tokio::spawn(async move {
            let before = missing::read(&folder);
            match recompute_folder(&state, &folder).await {
                Ok(Some(report)) => announce(&state, &report),
                Ok(None) => {
                    if let Some(missing) =
                        missing::read(&folder).filter(|m| before.as_ref() != Some(m))
                    {
                        announce_missing(&state, &missing);
                    }
                }
                Err(error) => log::warn!("burn report for {}: {error}", folder.display()),
            }
            RUNTIME.lock().unwrap().running.remove(&folder);
        });
    }
}

fn announce(state: &AppState, report: &BurnReport) {
    let label = match report.status {
        Status::Provisional => "provisional",
        Status::Final => "final",
    };
    let bound = |yes: bool| if yes { "at least " } else { "" };
    let cut = report.incomplete.is_some();
    let message = format!(
        "{}Burn report ({label}{}): {}{:.2} ± {:.2} kN·s, burn {}{:.2} s, peak {}{:.2} kN — {}",
        if cut {
            "Not the whole burn was recorded. "
        } else {
            ""
        },
        if report.simulated { ", simulated" } else { "" },
        bound(report.impulse_lower_bound),
        report.total_impulse_ns / 1000.0,
        report.impulse_sigma_ns / 1000.0,
        bound(cut),
        report.burn_time_s,
        bound(report.impulse_lower_bound),
        report.peak_thrust_n / 1000.0,
        report.capture_label
    );
    log::info!("{message}");
    state.add_temporary_notification(message);
}

fn announce_missing(state: &AppState, missing: &missing::Missing) {
    let message = format!("{} — {}", missing.text, missing.capture_label);
    log::warn!("{message}");
    state.add_temporary_notification(message);
}

/// A report computation: [`compute`], or a stand-in in tests.
pub(super) type Compute = fn(&Inputs, Meta) -> Result<BurnReport, String>;

/// Starts the live provisional report of each capture that is due, on the
/// blocking pool, and returns at once.
pub(super) fn live_tick(state: &Arc<AppState>, now: i64, compute: Compute) {
    let captures = state.recording_store.captures();
    for capture in captures
        .iter()
        .filter(|c| matches!(c.kind, EventKind::Launch | EventKind::Hitl))
    {
        let due = now >= capture.event_start_ms + LIVE_AFTER_START_MS
            || capture.event_end_ms.is_some_and(|end| now >= end);
        if !due || !RUNTIME.lock().unwrap().seen.insert(capture.serial) {
            continue;
        }
        let mut inputs = Inputs::default();
        inputs.set_station_ratings();
        {
            let cache = state.recent_telemetry_cache.lock().unwrap();
            for row in cache
                .iter()
                .filter(|r| r.timestamp_ms >= capture.window_start_ms)
            {
                let values: Vec<Option<f64>> = row
                    .marked_values()
                    .iter()
                    .map(|v| v.map(f64::from))
                    .collect();
                inputs.push_gs(row.timestamp_ms, &row.data_type, &row.sender_id, &values);
            }
        }
        let meta = Meta {
            id: format!("live-{}", capture.serial),
            capture_id: None,
            capture_label: capture.label.clone(),
            mode: capture.station_mode.clone(),
            // The capture's provenance holds the sim switches it opened under.
            simulated: provenance_is_simulated(capture.provenance.as_deref()),
            created_ms: now,
            motor_setup: crate::motor_provider::stamped(&capture.details),
        };
        let state = state.clone();
        let serial = capture.serial;
        let label = capture.label.clone();
        tokio::task::spawn_blocking(move || match compute(&inputs, meta.clone()) {
            Ok(report) => {
                let mut rt = RUNTIME.lock().unwrap();
                if rt.saved.contains(&serial) {
                    return; // the saved capture's report replaces it
                }
                rt.live.insert(serial, report.clone());
                drop(rt);
                announce(&state, &report);
            }
            Err(error) if missing::is_missed(&error, &meta.mode) => {
                let missing = missing::Missing::new(&meta, error);
                let mut rt = RUNTIME.lock().unwrap();
                if rt.saved.contains(&serial) {
                    return; // the saved capture's calculation replaces it
                }
                rt.live_missing.insert(serial, missing.clone());
                drop(rt);
                announce_missing(&state, &missing);
            }
            Err(error) => log::info!("no live burn report for {label}: {error}"),
        });
    }
}

/// The saved report of a capture folder, its `simulated` flag as the
/// capture's provenance says ([`real_capture`]).
pub(crate) fn read_report(folder: &Path) -> Option<BurnReport> {
    let mut report: BurnReport =
        serde_json::from_slice(&std::fs::read(folder.join(REPORT_FILE)).ok()?).ok()?;
    if report.simulated && real_capture(folder) {
        report.simulated = false;
        report.quality_flags.retain(|f| f.code != "simulated");
        report.flags.retain(|c| c != "simulated");
    }
    Some(report)
}

/// Whether a capture folder's manifest says its data came from hardware.
/// Reports and fire records saved before the station stopped treating HITL as
/// simulation were marked simulated in HITL mode (and when a sim switch was on
/// at a later recompute); a capture with a `hardware` provenance shows them as
/// real. The stored files are not rewritten. A capture recorded before
/// provenance was kept (no `provenance`) keeps the stored flag.
pub(crate) fn real_capture(folder: &Path) -> bool {
    crate::recording_store::read_manifest(folder)
        .is_some_and(|m| !m.simulated && m.provenance.as_deref() == Some("hardware"))
}

/// [`real_capture`] for a saved report id (`launch.<folder>`, `hitl.<folder>`).
pub(crate) fn report_capture_is_real(root: &Path, report_id: &str) -> bool {
    folder_for_id(root, report_id).is_some_and(|f| real_capture(&f))
}

fn report_id(kind: EventKind, folder_name: &str) -> String {
    format!("{}.{folder_name}", kind.id())
}

fn folder_for_id(root: &Path, id: &str) -> Option<PathBuf> {
    let (kind, name) = id.split_once('.')?;
    let kind =
        EventKind::from_id(kind).filter(|k| matches!(k, EventKind::Launch | EventKind::Hitl))?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(
        crate::recording_store::events_dir(root)
            .join(kind.id())
            .join(name),
    )
}

/// Recomputes and saves the report of one capture folder. None when the
/// capture holds no burn or nothing changed.
pub(crate) async fn recompute_folder(
    state: &AppState,
    folder: &Path,
) -> anyhow::Result<Option<BurnReport>> {
    let supercharge = state.fill_targets_snapshot().nitrous.target_pressure_psi as f64;
    recompute_folder_in(
        &crate::recording_export::directory(state),
        folder,
        Some(supercharge),
    )
    .await
}

pub(crate) fn meta_for(manifest: &Manifest, folder_name: &str, now_ms: i64) -> Meta {
    Meta {
        id: report_id(manifest.event_type, folder_name),
        capture_id: Some(manifest.id.clone()),
        capture_label: manifest.label.clone(),
        mode: manifest.station_mode.clone(),
        simulated: manifest.simulated || provenance_is_simulated(manifest.provenance.as_deref()),
        created_ms: now_ms,
        motor_setup: crate::motor_provider::stamped(&manifest.details),
    }
}

/// [`recompute_folder`] with the fire archive under `data` and the
/// supercharge target given.
pub(crate) async fn recompute_folder_in(
    data: &Path,
    folder: &Path,
    supercharge_psi: Option<f64>,
) -> anyhow::Result<Option<BurnReport>> {
    let manifest = crate::recording_store::read_manifest(folder)
        .ok_or_else(|| anyhow::anyhow!("no manifest"))?;
    let mut inputs = Inputs::default();
    inputs.set_station_ratings();
    inputs.marks = crate::fire_archive::marks(data);
    let db = folder.join(CAPTURE_FILE);
    if db.exists() {
        read_capture_telemetry(&db, &mut inputs).await?;
    }
    let folder_owned = folder.to_path_buf();
    let manifest_owned = manifest.clone();
    let (daq, (external, htfp_role), kg50_note) = tokio::task::spawn_blocking(move || {
        let external = external_rows(&folder_owned, &manifest_owned);
        let note = external_kg50_note(&folder_owned, &manifest_owned, &external.0);
        (daq_rows(&folder_owned, &manifest_owned), external, note)
    })
    .await?;
    inputs.merge_daq(daq);
    inputs.merge_external(external, htfp_role);
    inputs.kg50_absent_note = kg50_note;
    let folder_name = folder
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_owned();
    let meta = meta_for(
        &manifest,
        &folder_name,
        crate::telemetry_task::get_current_timestamp_ms() as i64,
    );
    let mode = meta.mode.clone();
    // Off the async workers: the prediction may run FlightForge for up to its timeout.
    let computed = tokio::task::spawn_blocking(move || compute(&inputs, meta)).await?;
    let mut report = match computed {
        Ok(report) => report,
        Err(error) => {
            // A burn without a report is named with the reason (analysis
            // only: the recording's data are not touched).
            missing::keep(
                folder,
                Some(error.as_str()).filter(|e| missing::is_missed(e, &mode)),
            );
            log::info!("no burn report for {}: {error}", folder.display());
            return Ok(None);
        }
    };
    missing::keep(folder, None);
    let previous = read_report(folder);
    if previous.as_ref().is_some_and(|p| p.status == Status::Final)
        && report.status == Status::Provisional
    {
        return Ok(None); // never downgrade a final report
    }
    let plan = manifest
        .details
        .get("apogee_plan")
        .cloned()
        .filter(|v| !v.is_null());
    report.environment = std::mem::take(&mut report.environment).with_plan(plan.as_ref());
    report.archive_id =
        crate::fire_archive::ingest(data, &report, &manifest, plan, supercharge_psi)
            .map_err(|e| log::warn!("fire archive: {e}"))
            .ok();
    save(folder, &report)?;
    if let Some(choice) = &report.tank_pressure_source {
        // The capture shows the fire's tank PT source too.
        crate::recording_store::board_sd::set_detail(
            folder,
            "tank_pressure_source",
            serde_json::to_value(choice).unwrap_or_default(),
        )?;
    }
    if let Some(choice) = &report.chamber_pressure_source {
        // ... and its chamber PT source.
        crate::recording_store::board_sd::set_detail(
            folder,
            "chamber_pressure_source",
            serde_json::to_value(choice).unwrap_or_default(),
        )?;
    }
    if previous
        .is_some_and(|p| p.status == report.status && p.total_impulse_ns == report.total_impulse_ns)
    {
        return Ok(None); // unchanged: no second notification
    }
    Ok(Some(report))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("partial");
    std::fs::write(&tmp, bytes)?;
    std::fs::File::open(&tmp)?.sync_all()?;
    std::fs::rename(tmp, path)
}

pub(crate) fn curve_csv(curve: &[[f64; 2]]) -> String {
    let mut out = String::from("t_s,thrust_n\n");
    for [t, f] in curve {
        out.push_str(&format!("{t:.3},{f:.1}\n"));
    }
    out
}

fn save(folder: &Path, report: &BurnReport) -> std::io::Result<()> {
    if let Some(csv) = &report.samples_csv {
        write_atomic(&folder.join(SAMPLES_FILE), csv.as_bytes())?;
    }
    write_atomic(
        &folder.join(CURVE_FILE),
        curve_csv(&report.curve).as_bytes(),
    )?;
    write_atomic(
        &folder.join(REPORT_FILE),
        &serde_json::to_vec_pretty(report).unwrap_or_default(),
    )
}

pub(crate) fn list(root: &Path) -> Vec<BurnReport> {
    let mut out: Vec<BurnReport> = RUNTIME.lock().unwrap().live.values().cloned().collect();
    out.extend(flight_folders(root).iter().filter_map(|f| read_report(f)));
    out.sort_by_key(|r| std::cmp::Reverse(r.created_ms));
    out
}

/// The burns without a report, the live ones first, then the newest capture.
pub(super) fn list_missing(root: &Path) -> Vec<missing::Missing> {
    let live: Vec<missing::Missing> = RUNTIME
        .lock()
        .unwrap()
        .live_missing
        .values()
        .cloned()
        .collect();
    let mut folders = flight_folders(root);
    folders.sort();
    live.into_iter()
        .chain(folders.iter().rev().filter_map(|f| missing::read(f)))
        .collect()
}

pub(crate) fn find(root: &Path, id: &str) -> Option<BurnReport> {
    if let Some(serial) = id.strip_prefix("live-").and_then(|s| s.parse::<u64>().ok()) {
        return RUNTIME.lock().unwrap().live.get(&serial).cloned();
    }
    read_report(&folder_for_id(root, id)?)
}
